pub mod anchored_lane;
pub mod blocks;
mod checkout_gaps;
use super::symbol_render::search_symbol_kind_label as symbol_kind_label;
pub mod comparator;
pub mod confidence;
pub mod data_file;
pub use crate::search_state::evidence_descriptor;
pub mod exact_lane;
pub mod extensions;
pub(crate) mod external_disk_check;
mod external_exact;
mod external_pattern;
mod first_text_wait;
mod folder_scope;
pub use crate::search_state::generation_token;
pub(crate) use folder_scope::path_allowed_by_include_tests;
use folder_scope::{
    grep_path_exclusion, path_is_hidden_test_file, path_is_test_support_file, project_relative_path,
};
mod lane_gap;
pub mod lexical_lane;
pub use crate::search_state::memo;
pub(crate) mod matching_source_cache;
mod meaning_off;
pub(crate) use meaning_off::end_with_meaning_off;
mod embed_refusal;
mod nearest_names;
pub mod paging;
mod path_lookup;
mod query_embedding;
pub use crate::search_b2::plan_table;
use query_embedding::embed_query_for_dimension;
pub use query_embedding::with_precomputed_query_vector;
pub mod planner;
pub mod provenance;
mod recall_audit;
pub(crate) mod regex_route;
pub use crate::search_state::request_files;
pub(crate) mod rerank;
pub mod scoring;
pub(crate) mod snippet_bounds;
pub mod split_query;
pub mod telemetry;
pub mod trailer;
pub use crate::search_state::waits;
use trailer::fallback_search_envelope;

pub use comparator::{r3_cmp, score_free_r3_cmp, CandidateResult, RankedTuple, SymbolOffsetRange};
pub use evidence_descriptor::{
    compute_evidence_descriptor, CandidateEvidenceProvider, EvidenceDescriptor, EvidenceKind,
    EvidenceTier,
};
pub use generation_token::GenerationToken;
pub use plan_table::{
    LanePlanEntry, PlanTable, PlanTableError, SearchLaneKind, SearchShape, PINNED_PLAN_TABLE_JSON,
};

/// Immutable request input passed to a registered lane callback.
pub struct LaneInput<'a> {
    pub query: &'a str,
    pub shape: SearchShape,
    pub root: &'a Path,
    pub include_tests: bool,
    pub index: &'a SearchIndex,
}

#[derive(Debug, Clone)]
pub struct LaneExecution {
    pub kind: SearchLaneKind,
    pub candidates: Vec<CandidateResult>,
}

/// Lane-registration seam: every registration carries its execution callback.
pub trait SearchLane: Send + Sync {
    fn kind(&self) -> SearchLaneKind;
    fn plan_order_index(&self) -> usize {
        self.kind().default_plan_order_index()
    }
    fn execute(&self, _input: &LaneInput<'_>) -> std::io::Result<LaneExecution> {
        Ok(LaneExecution {
            kind: self.kind(),
            candidates: Vec::new(),
        })
    }
}

/// Lane-registration seam: registry holding participating search lanes.
#[derive(Default)]
pub struct LaneRegistry {
    lanes: HashMap<SearchLaneKind, Arc<dyn SearchLane>>,
}

impl LaneRegistry {
    pub fn new() -> Self {
        Self {
            lanes: HashMap::new(),
        }
    }

    pub fn register(&mut self, lane: Arc<dyn SearchLane>) {
        self.lanes.insert(lane.kind(), lane);
    }

    pub fn get(&self, kind: SearchLaneKind) -> Option<&Arc<dyn SearchLane>> {
        self.lanes.get(&kind)
    }

    pub fn registered_kinds(&self) -> Vec<SearchLaneKind> {
        let mut kinds: Vec<_> = self.lanes.keys().copied().collect();
        kinds.sort_by_key(|k| k.default_plan_order_index());
        kinds
    }
}

pub fn register_lane(registry: &mut LaneRegistry, lane: Arc<dyn SearchLane>) {
    registry.register(lane);
}

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rayon::prelude::*;
use serde::Deserialize;

use crate::commands::callgraph_store_adapter::known_callers;
use crate::commands::symbol_render::{
    build_container_outline, might_have_container_members, render_symbol_within_budget,
    BudgetedSymbolRenderStatus,
};
use crate::config::IndexKind;
use crate::context::{AppContext, SemanticIndexStatus};
use crate::data_layer::{outline::fill_owed, status::MeaningOff};
use crate::feature_status::{
    cause as feature_cause, observed_index_status, IndexEffective, IndexObservation, IndexPlane,
};
use crate::grep_executor::{self, GrepParams};
use crate::list_envelope::{ListEnvelope, Reason, Total, Unit};
use crate::pattern_compile::{self, CompileOpts, CompileResult};
use crate::protocol::{RawRequest, Response};
use crate::query_shape::{self, QueryKind, QueryShape};
use crate::search_index::{
    sort_grep_matches_by_mtime_desc, GrepMatch, GrepResult, IndexStatus, SearchIndex,
    INTERACTIVE_ARTIFACT_READ_BUDGET,
};
use crate::semantic_index::{
    query_embedding_is_busy, query_embedding_timeout_budget, strip_query_embedding_busy_marker,
    EmbeddingModel, QueryBudget, SemanticIndex, SemanticResult,
};
use crate::symbols::{Range, Symbol, SymbolKind};
use checkout_gaps::{data_meaning_search, CheckoutSemanticGaps};
use exact_lane::lexical_candidate_exactness;
#[cfg(test)]
use exact_lane::normalize_exact_phrase;
use extensions::try_read_with_budget;
use first_text_wait::wait_for_first_text_index;
pub use first_text_wait::{first_text_index_wait_needed, handle_first_index_search_deferred};
use lane_gap::{
    semantic_artifacts_busy_gap, semantic_embed_gap, semantic_not_loaded_gap, semantic_status_gap,
    SemanticLaneGap,
};
#[cfg(test)]
use path_lookup::with_watcher_live_for_test;
use path_lookup::{disclose_excluded_test_match, path_lookup_paths};

const DEFAULT_TOP_K: usize = 10;

/// Semantic candidate admission is ranking policy, not a public response-size limit.
/// Keeping it fixed prevents page-cap changes from rewriting the fused list.
pub const SEMANTIC_ENUMERATION_LIMIT: usize = 100;
const DEGRADED_GREP_FILE_LIMIT: usize = 1_000;
const DEGRADED_GREP_RESULT_LIMIT: usize = 100;
const DEGRADED_GREP_WALK_BUDGET: Duration = Duration::from_secs(10);
const SUPPRESS_STATUS_BAR_FIELD: &str = "_aft_suppress_status_bar";
const TRIGRAM_BUILDING_BOUNDED_WALK_DISCLOSURE: &str =
    "trigram index building; results from a bounded walk";

const BORROWED_SEMANTIC_LOADING: &str = "Semantic lane is loading the shared index";

/// The opening line of a reply served while a shared (borrowed) semantic index
/// is still loading, so only the index-backed lanes ran.
///
/// It names what was searched and what the exact pass found, never more: an
/// empty exact set is reported as empty. Calling the lexical list "complete
/// for exact matches" when the exact pass found nothing told readers a string
/// was absent from the project when it was only absent from the page.
fn borrowed_semantic_loading_notice(exact_match_files: usize) -> String {
    match exact_match_files {
        0 => format!(
            "{BORROWED_SEMANTIC_LOADING}; the trigram index's exact pass found no exact match for the query, so the results below are lexical matches on its words."
        ),
        1 => format!(
            "{BORROWED_SEMANTIC_LOADING}; results below come from the trigram index: the 1 file with an exact match first, then lexical matches."
        ),
        files => format!(
            "{BORROWED_SEMANTIC_LOADING}; results below come from the trigram index: the {files} files with an exact match first, then lexical matches."
        ),
    }
}
const STALE_CLI_SNAPSHOT_WARNING: &str = "Serving the last usable standing-root CLI snapshot after its freshness could not be verified; rerun `npx @cortexkit/aft index` to refresh it.";
/// Cap on the rank-0 full-symbol preview. Sized to absorb the follow-up zoom for
/// virtually every real function/type so the agent doesn't re-read a file it
/// already saw in search; a symbol exceeding it falls back to the line-budget
/// preview + "+N more lines". aft_zoom itself is uncapped, but search expansion is
/// automatic (not explicitly requested), so a runaway giant stays bounded.
const RANK0_FULL_SNIPPET_MAX_LINES: usize = 250;

/// Appended under the rank-0 snippet ONLY when the complete symbol was shown
/// (full expansion, not the capped preview). Tells the agent the body is the live
/// on-disk content so it can edit directly instead of spending a redundant
/// zoom/read — which is the entire point of the full-symbol expansion. It must
/// never appear on a partial preview (ranks 1-2, or the >cap fallback that ends
/// in "+N more lines"), where re-reading IS needed.
const RANK0_FULL_SYMBOL_NOTICE: &str =
    "full symbol shown as-is from disk; edit directly from this context — no need to re-read or zoom first";

#[derive(Debug, Clone)]
pub struct HybridResult {
    pub file: PathBuf,
    pub name: String,
    pub kind: SymbolKind,
    pub start_line: u32,
    pub end_line: u32,
    pub exported: bool,
    pub score: f32,
    pub source: &'static str,
    pub semantic_score: Option<f32>,
    pub lexical_score: Option<f32>,
    pub hybrid_boosted: bool,
    pub exact: bool,
    pub(crate) textual_evidence: bool,
    pub(crate) fusion_score: f32,
    pub snippet: String,
}

#[derive(Debug, Deserialize)]
struct SemanticSearchParams {
    query: String,
    #[serde(default = "default_top_k", alias = "topK")]
    top_k: usize,
    #[serde(default)]
    offset: usize,
    #[serde(default, alias = "includeTests")]
    include_tests: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchMode {
    Regex,
    Literal,
    Semantic,
    Hybrid,
}

struct RuntimeReadinessSource<'a> {
    ctx: &'a AppContext,
}

impl extensions::ReadinessSource for RuntimeReadinessSource<'_> {
    fn sample(&self) -> extensions::ReadinessObservation<'_> {
        use extensions::{
            ReadinessObservation, SemanticReadiness, SemanticSnapshot, SymbolIndexStatus,
            SymbolReadiness, TrigramReadiness,
        };

        // With the data layer on and semantic search on for the root, the
        // lane is the data layer's meaning plane, sampled as it stands now
        // and retained, so the ranking reads the generation admitted here.
        let data_semantic = crate::commands::data_search::DataSemantic::current(self.ctx);
        let semantic = if let Some(data) = data_semantic {
            SemanticReadiness {
                status: data.status(),
                snapshot: data
                    .serving()
                    .map(|meaning| SemanticSnapshot::from_data(Arc::clone(meaning))),
                evicted: false,
                lock_contended: false,
            }
        } else {
            match try_read_with_budget(
                self.ctx.semantic_index_status(),
                INTERACTIVE_ARTIFACT_READ_BUDGET,
            ) {
                Some(status) => {
                    let status = status.clone();
                    if matches!(status, SemanticIndexStatus::Ready { .. }) {
                        match try_read_with_budget(
                            self.ctx.semantic_index(),
                            INTERACTIVE_ARTIFACT_READ_BUDGET,
                        ) {
                            Some(index) => {
                                let evicted = index.is_none();
                                let snapshot =
                                    (!evicted).then(|| SemanticSnapshot::from_guard(index));
                                SemanticReadiness {
                                    evicted,
                                    status,
                                    snapshot,
                                    lock_contended: false,
                                }
                            }
                            None => SemanticReadiness {
                                status,
                                snapshot: None,
                                evicted: false,
                                lock_contended: true,
                            },
                        }
                    } else {
                        SemanticReadiness {
                            status,
                            snapshot: None,
                            evicted: false,
                            lock_contended: false,
                        }
                    }
                }
                None => SemanticReadiness {
                    status: SemanticIndexStatus::Building {
                        stage: "status_lock".to_string(),
                        files: None,
                        entries_done: None,
                        entries_total: None,
                    },
                    snapshot: None,
                    evicted: false,
                    lock_contended: true,
                },
            }
        };

        let trigram = if crate::commands::data_search::DataText::ready(self.ctx).is_some() {
            TrigramReadiness {
                status: IndexStatus::Ready,
                snapshot: None,
                data_view: true,
                evicted: false,
                lock_contended: false,
            }
        } else {
            // No text plane serves yet: building while the checkout's first
            // publication is on the way, otherwise a bounded scan answers.
            let building = crate::data_layer::surfaces::report(self.ctx)
                .is_some_and(|report| report.text.status == crate::data_layer::surfaces::BUILDING);
            TrigramReadiness {
                status: if building {
                    IndexStatus::Building
                } else {
                    IndexStatus::Fallback
                },
                snapshot: None,
                evicted: false,
                lock_contended: false,
                data_view: false,
            }
        };

        let symbol_cache = self.ctx.symbol_cache();
        let symbol = match try_read_with_budget(&symbol_cache, INTERACTIVE_ARTIFACT_READ_BUDGET) {
            Some(cache) if cache.len() > 0 && !fill_owed(&symbol_cache) => SymbolReadiness {
                status: SymbolIndexStatus::Ready,
                snapshot: Some(Arc::new(cache.clone())),
                evicted: false,
                lock_contended: false,
            },
            Some(_) => SymbolReadiness {
                status: SymbolIndexStatus::Building,
                snapshot: None,
                evicted: true,
                lock_contended: false,
            },
            None => SymbolReadiness {
                status: SymbolIndexStatus::Building,
                snapshot: None,
                evicted: false,
                lock_contended: true,
            },
        };

        ReadinessObservation {
            semantic,
            trigram,
            symbol,
        }
    }

    fn bounded_first_search_wait(&self) -> extensions::ReadinessWait {
        wait_for_first_text_index(self.ctx)
    }
}

#[derive(Debug, Clone)]
struct DegradedGrepFallbackResult {
    grep: GrepResult,
    file_cap_reached: bool,
    file_limit: usize,
    candidate_files: usize,
    walk_budget_reached: bool,
}

#[derive(Debug, Clone, Default)]
struct ExternalBorrowMetadata {
    drift_count: usize,
    ignore_rules_differ: bool,
    degraded_reason: Option<&'static str>,
    standing_snapshot: bool,
    strict_verification_required: bool,
}

impl ExternalBorrowMetadata {
    fn record_drift(&mut self, drift_count: usize, ignore_rules_differ: bool) {
        self.drift_count = self.drift_count.max(drift_count);
        self.ignore_rules_differ |= ignore_rules_differ;
    }

    fn stale_cli_snapshot(&self) -> bool {
        self.standing_snapshot && (self.strict_verification_required || self.drift_count > 0)
    }
}

fn standing_snapshot_metadata(
    external_root: &Path,
    storage_dir: Option<&Path>,
) -> ExternalBorrowMetadata {
    let db_path = crate::storage_path::storage_dir(storage_dir).join("aft.db");
    if !db_path.is_file() {
        return ExternalBorrowMetadata::default();
    }

    let resolved_target = std::fs::canonicalize(external_root)
        .unwrap_or_else(|_| external_root.to_path_buf())
        .display()
        .to_string();
    let Ok(conn) = crate::db::open(&db_path) else {
        return ExternalBorrowMetadata::default();
    };
    conn.close_in_background();
    let Ok(needs_strict_verify) =
        crate::db::standing_roots::needs_strict_verify_for_resolved_target(
            &conn,
            &resolved_target,
            IndexKind::Search,
        )
    else {
        return ExternalBorrowMetadata::default();
    };

    let Some(strict_verification_required) = needs_strict_verify else {
        return ExternalBorrowMetadata::default();
    };
    ExternalBorrowMetadata {
        standing_snapshot: true,
        strict_verification_required,
        ..ExternalBorrowMetadata::default()
    }
}

pub(crate) fn search_cancellation_requested() -> bool {
    crate::executor::current_job_cancelled()
}

/// `req` answered from `external`, the data-layer checkout of the repository
/// at `root` outside the configured root, with what today's external replies
/// carry: `external_root`, and, for a daemonless query of a standing root,
/// the stale CLI snapshot warning when the root still owes a strict
/// verification (its durable flag that only a full `aft index` run clears)
/// or files changed since the snapshot the checkout holds; the answer is then
/// partial.
fn cancelled_search_response(req: &RawRequest) -> Response {
    cancelled_search_response_from_id(&req.id)
}

fn cancelled_search_response_from_id(request_id: &str) -> Response {
    Response::error(
        request_id,
        "request_cancelled",
        "Search request cancelled because its route closed.",
    )
}

pub(crate) mod entry;

#[cfg(test)]
use aft_engine::test_bridge::search_misc as test_bridge;
pub use entry::handle_semantic_search;

/// Render a direct child search with the absolute paths used by the external search hook.
#[cfg(any(test, feature = "test-support"))]
pub fn direct_external_search_for_test(req: &RawRequest, ctx: &AppContext) -> Response {
    with_absolute_result_paths(|| handle_parent_child_search(req, ctx))
}

/// Parent-folder children may have no publication yet. Their reader engines
/// must still run the bounded exact/lexical scan while the indexes warm.
pub(crate) fn handle_parent_child_search(req: &RawRequest, ctx: &AppContext) -> Response {
    handle_child_search(req, ctx, None)
}

pub(crate) enum ChildPatternPage {
    Regex(regex_route::ChildPage),
    Split(split_query::ChildPage),
}

pub(crate) fn handle_child_search(
    req: &RawRequest,
    ctx: &AppContext,
    pattern_page: Option<&mut Option<ChildPatternPage>>,
) -> Response {
    crate::bounded_io::with_skip_disclosure(|| {
        let config = ctx.config();
        let mut response = handle_semantic_search_with_disk_fallback(
            req,
            ctx,
            config.indexes.trigram || config.indexes.semantic,
            pattern_page,
        );
        entry::disclose_skipped_folders(req, ctx, &mut response);
        response
    })
}

thread_local! {
    static ABSOLUTE_RESULT_PATHS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The borrowed engine keeps its own root for indexing and source reads, but
/// its paths must remain absolute for a caller in another project. Rendering
/// runs synchronously on this thread; parallel file reads finish before it.
/// If rendering moves to another thread, pass this presentation state there
/// explicitly or external hits will become ambiguous again.
pub(crate) fn with_absolute_result_paths<R>(run: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            ABSOLUTE_RESULT_PATHS.with(|absolute| absolute.set(self.0));
        }
    }
    let _restore = Restore(ABSOLUTE_RESULT_PATHS.with(|absolute| absolute.replace(true)));
    run()
}

/// An empty prefix leaves an absolute result path intact when stripped.
fn result_display_root(project_root: &Path) -> &Path {
    if ABSOLUTE_RESULT_PATHS.with(std::cell::Cell::get) {
        Path::new("")
    } else {
        project_root
    }
}

fn handle_semantic_search_with_disk_fallback(
    req: &RawRequest,
    ctx: &AppContext,
    allow_disk_fallback: bool,
    pattern_page: Option<&mut Option<ChildPatternPage>>,
) -> Response {
    let config = ctx.config();
    let _pin = false.then(|| ctx.pin_config_to(config));
    // Every phase of this request reads its candidate files through one set,
    // so each file is read from disk once (see `request_files`).
    let _request_files = request_files::install();
    use extensions::{RawQuery, Root, Token};

    let page_request = match paging::parse_public_page_request(&req.params) {
        Ok(request) => request,
        Err(error) => return Response::error(&req.id, error.code(), error.to_string()),
    };
    let entry::SearchInput { query, pattern } = match entry::SearchInput::parse(req) {
        Ok(input) => input,
        Err(response) => return response,
    };
    let raw_query = RawQuery::new(query);
    let project_root = grep_executor::project_root(ctx);
    let (external_root, _folder_scope) = match folder_scope::begin(req, ctx, &project_root) {
        std::ops::ControlFlow::Continue(scope) => scope,
        std::ops::ControlFlow::Break(response) => return response,
    };
    // Compose routing, plans, variants and readiness at the command boundary.
    let extensions = crate::commands::semantic_search::planner::install_defaults();
    let import_building = false;
    let allow_disk_fallback = allow_disk_fallback || import_building;
    if let Some((original, pattern)) = pattern {
        let response = handle_pattern_request(
            req,
            ctx,
            page_request,
            extensions,
            (!query.trim().is_empty()).then_some(query),
            pattern.text(original),
            &pattern.compiled,
            external_root.as_deref(),
            pattern_page,
        );
        return entry::disclose_pattern(response, original, &pattern);
    }
    if let Some(reason) = ctx
        .cache_unavailable_reason()
        .filter(|_| external_root.is_none() || folder_scope::file().is_none())
    {
        let code = crate::root_cache::cache_status_code(&reason);
        let disclosure = if code == crate::root_cache::CACHE_DIR_BUSY {
            "cache_dir_busy; bounded lexical walk only"
        } else {
            "cache_dir_unavailable; bounded lexical walk only"
        };
        let params = match serde_json::from_value::<SemanticSearchParams>(req.params.clone()) {
            Ok(params) => params,
            Err(error) => return Response::error(&req.id, "invalid_request", error.to_string()),
        };
        let shape = query_shape::classify(&params.query);
        let mut response = semantic_unavailable_grep_fallback_response(
            req,
            ctx,
            &params,
            &shape,
            code,
            if reason.starts_with(code) {
                reason.clone()
            } else {
                format!("{code}: {reason}")
            },
            disclosure,
            false,
            false,
            vec![],
            external_root.as_deref().unwrap_or(&project_root),
            params.top_k,
        );
        response.data["cache_unavailable_reason"] = serde_json::json!(code);
        return response;
    }
    let (shape, facts) = extensions.classify(&raw_query);
    let variants = extensions.variants(Token {
        index: 0,
        text: raw_query.original_query(),
    });
    let runtime_source = RuntimeReadinessSource { ctx };
    let readiness_source: &dyn extensions::ReadinessSource = &runtime_source;
    let root = Root::new(
        external_root.as_deref().unwrap_or(&project_root),
        readiness_source,
    );
    let mut readiness = extensions.sample_readiness(&root);
    if readiness.cancelled() {
        return cancelled_search_response(req);
    }
    let mut plan = extensions.plan(&shape, &facts, &readiness);
    // Admission skips the first-search wait when the semantic index is ready,
    // but a query that needs exact evidence still depends on the trigram
    // index. Wait for a loading trigram index here, within the same budget,
    // and plan again from a fresh sample. Waiting later, at ranking, is not
    // enough: if the query embedding then fails, the lexical fallback is
    // chosen from this plan and would scan files instead of using the index
    // that finished loading meanwhile.
    if readiness.semantic_index && !readiness.lexical_index && plan_needs_exact_index(&plan) {
        if let (None, Some(source)) = (root.fixed_readiness(), root.source()) {
            if source.bounded_first_search_wait() == extensions::ReadinessWait::Cancelled {
                return cancelled_search_response(req);
            }
            readiness = extensions.sample_readiness(&root);
            if readiness.cancelled() {
                return cancelled_search_response(req);
            }
            plan = extensions.plan(&shape, &facts, &readiness);
        }
    }
    if plan.contains(SearchLaneKind::Exact) {
        plan.exact_input = Some(crate::search_b2::router::exact_input(
            &raw_query, shape, &facts,
        ));
    }
    if plan.contains(SearchLaneKind::Variants) {
        plan.variants = variants.into_iter().map(|variant| variant.text).collect();
    }

    let _embedding_attribution = crate::search_b2::embed_counter::install(req.id.clone());
    let mut response = handle_semantic_search_inner(
        req,
        ctx,
        page_request,
        extensions,
        &plan,
        external_root.as_deref(),
        allow_disk_fallback,
    );
    if response.success {
        let embedding_counts = crate::search_b2::embed_counter::read(&req.id);
        attach_search_execution_metadata(&mut response, &plan, embedding_counts);
        if import_building && response.data.get("index_read_gap").is_none() {
            let mut text = response.data["text"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            if let Some(body) = response.data.as_object_mut() {
                disclose_index_gaps(
                    &["legacy text and symbol import building".into()],
                    &mut text,
                    body,
                );
                body.insert("text".into(), serde_json::json!(text));
            }
        }
        attach_not_opened_notice(
            &mut response,
            req,
            ctx,
            &plan,
            external_root.as_deref(),
            &project_root,
        );
        if external_root.is_none() {
            SearchLaneStatus::observe_current(ctx).attach_labels(&mut response, ctx, req);
        }
    }
    response
}

/// Tell the agent, once per session and root, that a query which would have
/// used semantic results got none because nobody has the project open, so
/// AFT does not embed it (see `semantic_admission`). The agent is told to ask
/// the user rather than enable it itself. Later searches in the session stay
/// silent; the lane footer still says `semantic: off (not opened)`.
fn attach_not_opened_notice(
    response: &mut Response,
    req: &RawRequest,
    ctx: &AppContext,
    plan: &extensions::LanePlan<'_>,
    external_root: Option<&Path>,
    project_root: &Path,
) {
    let would_use_semantic = ctx.config().indexes.semantic
        && !plan.contains(SearchLaneKind::Semantic)
        && crate::commands::semantic_search::planner::lane_plan::legal_lanes(
            plan.shape,
            &plan.query_facts,
        )
        .contains(&SearchLaneKind::Semantic);
    if !would_use_semantic {
        return;
    }
    // This session's own root records why it has no semantic index; another
    // project searched with `path` is judged by the same admission rule.
    let searched_root = match external_root {
        Some(root) => {
            let standing_roots = ctx.config().index.roots.clone();
            if crate::semantic_admission::admission(root, &standing_roots).admits() {
                return;
            }
            root
        }
        None => {
            let observed = observed_index_status(ctx, ctx, IndexPlane::Semantic);
            if observed.unavailable_reason.as_deref() != Some(feature_cause::SEMANTIC_NOT_OPENED) {
                return;
            }
            project_root
        }
    };
    let Some(notice) = crate::semantic_admission::take_notice(req.session(), searched_root) else {
        return;
    };
    let Some(data) = response.data.as_object_mut() else {
        return;
    };
    if let Some(text) = data.get_mut("text") {
        if let Some(current) = text.as_str() {
            *text = serde_json::json!(format!("{current}\n{notice}"));
        }
    }
    data.insert("semantic_notice".to_string(), serde_json::json!(notice));
}

/// Serve a request that carries a `pattern`. With `pattern` alone, the
/// pattern runs the ranked regex route (one result per matching file,
/// definitions first). With `query` beside it, the split-query plan runs (see
/// `split_query`). Neither consults the query-shape classifier that picks the
/// lanes for a query-only request.
fn handle_pattern_request(
    req: &RawRequest,
    ctx: &AppContext,
    page_request: paging::ValidatedPageRequest,
    extensions: &dyn extensions::SearchExtensions,
    prose: Option<&str>,
    pattern: &str,
    compiled: &pattern_compile::CompiledPattern,
    external_root: Option<&Path>,
    pattern_page: Option<&mut Option<ChildPatternPage>>,
) -> Response {
    use extensions::Root;

    if let Some(root) = external_root {
        return external_pattern::handle(
            req,
            ctx,
            page_request,
            extensions,
            prose,
            pattern,
            compiled,
            root,
        );
    }
    let project_root = grep_executor::project_root(ctx);
    let runtime_source = RuntimeReadinessSource { ctx };
    let root = Root::new(
        &project_root,
        &runtime_source as &dyn extensions::ReadinessSource,
    );
    let readiness = extensions.sample_readiness(&root);
    if readiness.cancelled() || search_cancellation_requested() {
        return cancelled_search_response(req);
    }
    let include_tests = req
        .params
        .get("include_tests")
        .or_else(|| req.params.get("includeTests"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let _embedding_attribution = crate::search_b2::embed_counter::install(req.id.clone());
    let (plan, mut response) = match prose {
        None => {
            let plan = extensions.plan(
                &SearchShape::Regex,
                &crate::commands::semantic_search::planner::lane_plan::no_query_facts(),
                &readiness,
            );
            let semantic_status = try_read_with_budget(
                ctx.semantic_index_status(),
                INTERACTIVE_ARTIFACT_READ_BUDGET,
            )
            .map_or("unavailable", |status| semantic_status_label(&status));
            let mut response = handle_grep_search(
                req,
                ctx,
                pattern,
                page_request.offset(),
                page_request.top_k(),
                &query_shape::classify(pattern),
                SearchMode::Regex,
                semantic_status,
                Vec::new(),
                &project_root,
                include_tests,
                page_request,
                extensions,
                &plan,
                Some(compiled),
                None,
                pattern_page,
            );
            if let Some(data) = response.data.as_object_mut() {
                data.insert("query".to_string(), serde_json::json!(""));
                data.insert("pattern".to_string(), serde_json::json!(pattern));
            }
            (plan, response)
        }
        Some(prose) => {
            let plan = split_query_plan(extensions, prose, &readiness);
            handle_split_search(
                req,
                ctx,
                page_request,
                extensions,
                plan,
                &project_root,
                prose,
                pattern,
                compiled,
                include_tests,
                None,
                pattern_page,
            )
        }
    };
    if response.success {
        let embedding_counts = crate::search_b2::embed_counter::read(&req.id);
        attach_search_execution_metadata(&mut response, &plan, embedding_counts);
        SearchLaneStatus::observe_current(ctx).attach_labels(&mut response, ctx, req);
    }
    response
}

/// The lane plan of a split request: exactly the plan `query` alone would
/// run, so the base order is the query-only ranking, plus the admission lane
/// that carries admitted definitions into the canonical list. A prose that
/// classifies as a regex runs as natural language, because the pattern is
/// the request's regex.
fn split_query_plan<'a>(
    extensions: &dyn extensions::SearchExtensions,
    prose: &str,
    readiness: &extensions::Readiness<'a>,
) -> extensions::LanePlan<'a> {
    let raw_query = extensions::RawQuery::new(prose);
    let (mut shape, facts) = extensions.classify(&raw_query);
    if shape == SearchShape::Regex {
        shape = SearchShape::NaturalLanguage;
    }
    let mut plan = extensions.plan(&shape, &facts, readiness);
    if plan.contains(SearchLaneKind::Exact) {
        plan.exact_input = Some(crate::search_b2::router::exact_input(
            &raw_query, shape, &facts,
        ));
    }
    if plan.contains(SearchLaneKind::Variants) {
        plan.variants = extensions
            .variants(extensions::Token {
                index: 0,
                text: raw_query.original_query(),
            })
            .into_iter()
            .map(|variant| variant.text)
            .collect();
    }
    plan.selected_lanes.push(SearchLaneKind::PatternDefinition);
    plan.executed_callbacks
        .push(SearchLaneKind::PatternDefinition);
    plan
}

/// The pattern's ranked file list: every file the ready trigram index admits,
/// verified within the regex route's bounds, or, without a ready index, the
/// files a bounded grep scan finds.
fn collect_pattern_list(
    req: &RawRequest,
    ctx: &AppContext,
    project_root: &Path,
    compiled: &pattern_compile::CompiledPattern,
    include_tests: bool,
    pattern: &str,
) -> Result<split_query::PatternList, Response> {
    if let Some(collection) = regex_route_collection(ctx, compiled, include_tests) {
        return Ok(match collection {
            Ok(collection) => {
                split_query::PatternList::from_collection(collection, project_root, pattern)
            }
            Err(error) => split_query::PatternList::from_index_failure(pattern, error),
        });
    }
    let scope = grep_executor::resolve_grep_scope(
        ctx,
        None,
        split_query::BOUNDED_SCAN_MATCH_LIMIT,
        &req.id,
        req.session(),
        ctx,
    )?;
    let params = GrepParams {
        include: Vec::new(),
        exclude: Vec::new(),
        max_results: split_query::BOUNDED_SCAN_MATCH_LIMIT,
        path_exclusion: grep_path_exclusion(include_tests),
    };
    Ok(split_query::PatternList::from_bounded_scan(
        waits::timed(waits::SearchWait::Grep, || {
            folder_scope::grep(ctx, compiled, &scope, &params)
        }),
        project_root,
        pattern,
    ))
}

/// The prose's semantic candidates for a split request, or why the semantic
/// lane could not serve.
struct SplitSemantic {
    results: Vec<SemanticResult>,
    /// More candidates existed past the fixed enumeration limit.
    more_available: bool,
    /// Status label reported in the reply's `semantic_status`.
    status: &'static str,
    /// The line that opens the reply when the lane did not serve, or served
    /// only part of the corpus; `None` when there is nothing to explain (a
    /// lane configured off).
    gap: Option<String>,
    /// The lane served: its candidates are in `results`.
    served: bool,
    /// The prose's embedding, when the lane served from the resident index;
    /// it scores the pattern's definitions for admission.
    query_vector: Option<Vec<f32>>,
    /// The semantic index status when it was not ready. The opening line is
    /// then worded after ranking, because the borrowed-index notice names
    /// how many files the exact pass matched.
    not_ready: Option<SemanticIndexStatus>,
    /// Gaps of a views-on checkout answer, disclosed like a query-only reply.
    checkout_gaps: Option<CheckoutSemanticGaps>,
    /// The data layer's meaning plane the candidates came from, which then
    /// scores the pattern's definitions too.
    data_meaning: Option<Arc<crate::commands::data_search::DataMeaning>>,
    /// Set when this computer cannot search by meaning; see [`meaning_off`].
    off: Option<MeaningOff>,
}

impl SplitSemantic {
    fn unavailable(status: &'static str, gap: impl Into<String>) -> Self {
        Self {
            results: Vec::new(),
            more_available: false,
            status,
            gap: Some(gap.into()),
            served: false,
            query_vector: None,
            not_ready: None,
            checkout_gaps: None,
            data_meaning: None,
            off: None,
        }
    }

    /// A lane whose index is not ready, `status`, described as the query-only
    /// paths describe it.
    fn not_ready(ctx: &AppContext, status: SemanticIndexStatus) -> Self {
        let state = semantic_lane_state(ctx, semantic_status_label(&status), &status, 0);
        Self {
            results: Vec::new(),
            more_available: false,
            status: state.semantic_status,
            gap: state.opening_line(),
            served: false,
            query_vector: None,
            off: meaning_off::from_status(&status),
            not_ready: Some(status),
            checkout_gaps: None,
            data_meaning: None,
        }
    }

    fn from_gap(gap: SemanticLaneGap) -> Self {
        let mut lane = Self::unavailable(gap.semantic_status, gap.detail);
        lane.off = gap.off;
        if lane.off.is_some() {
            lane.gap = None;
        }
        lane
    }
}

/// Reason an `aft_search` reply gives when the semantic index status could
/// not be read within the interactive budget.
const SEMANTIC_STATUS_BUSY: &str = "semantic index status remained busy";

fn split_semantic_results(
    ctx: &AppContext,
    prose: &str,
    include_tests: bool,
    project_root: &Path,
    plan: &extensions::LanePlan<'_>,
) -> SplitSemantic {
    if let Some(meaning) = data_meaning_for(ctx, plan) {
        return split_semantic_from_data(ctx, prose, include_tests, project_root, plan, meaning);
    }
    // Every disclosure below comes from the functions the query-only paths
    // use, so a split reply words a semantic lane state exactly as a
    // query-only reply against the same index does.
    let Some(status) = try_read_with_budget(
        ctx.semantic_index_status(),
        INTERACTIVE_ARTIFACT_READ_BUDGET,
    )
    .map(|status| status.clone()) else {
        return SplitSemantic::unavailable("unavailable", SEMANTIC_STATUS_BUSY);
    };
    if !matches!(status, SemanticIndexStatus::Ready { .. }) {
        // A query-only request against an index that is not ready is served
        // by `handle_engine_only_search`, which describes the lane with
        // `semantic_lane_state`; a split request describes it the same way.
        return SplitSemantic::not_ready(ctx, status);
    }
    let mass_refresh_pending = status.mass_refresh_pending();
    // With views enabled, the root's own checkout view serves the semantic
    // lane; it is `None` for every views-off root.
    let loaded = match semantic_index_loaded_with_budget(ctx) {
        Ok(loaded) => loaded,
        Err(()) => return SplitSemantic::from_gap(semantic_artifacts_busy_gap()),
    };
    if !loaded {
        return SplitSemantic::from_gap(semantic_not_loaded_gap());
    }
    let query_vector = match embed_query(prose, ctx) {
        Ok(vector) => vector,
        Err(error) => return SplitSemantic::from_gap(semantic_embed_gap(&error)),
    };
    let fetch_limit = SEMANTIC_ENUMERATION_LIMIT.saturating_add(1);
    let ann_cost = telemetry::CostPhase::start("ann");
    let checkout_gaps: Option<CheckoutSemanticGaps> = None;
    let mut results = {
        match try_read_with_budget(ctx.semantic_index(), INTERACTIVE_ARTIFACT_READ_BUDGET) {
            Some(index) => index
                .as_ref()
                .map(|index| {
                    waits::timed(waits::SearchWait::VectorSearch, || {
                        index.search_filtered(
                            &query_vector,
                            fetch_limit,
                            folder_scope::candidates(project_root, include_tests),
                        )
                    })
                })
                .unwrap_or_default(),
            None => return SplitSemantic::from_gap(semantic_artifacts_busy_gap()),
        }
    };
    if ctx.shared_artifacts_read_only() {
        results.retain(|result| result.file.is_file());
    }
    let more_available = results.len() > SEMANTIC_ENUMERATION_LIMIT;
    drop(ann_cost);
    results.truncate(SEMANTIC_ENUMERATION_LIMIT);
    SplitSemantic {
        results,
        more_available,
        status: if let Some(gaps) = &checkout_gaps {
            gaps.status()
        } else if mass_refresh_pending.is_some() {
            "refreshing"
        } else {
            "ready"
        },
        gap: mass_refresh_pending.map(semantic_mass_refresh_disclosure),
        served: true,
        query_vector: Some(query_vector),
        not_ready: None,
        checkout_gaps,
        data_meaning: None,
        off: None,
    }
}

/// [`split_semantic_results`] when the data layer's meaning plane serves the
/// lane: `meaning` is the plane readiness admitted, `None` when it cannot
/// serve this request. Worded as the query-only paths word the same state.
fn split_semantic_from_data(
    ctx: &AppContext,
    prose: &str,
    include_tests: bool,
    project_root: &Path,
    plan: &extensions::LanePlan<'_>,
    meaning: Option<Arc<crate::commands::data_search::DataMeaning>>,
) -> SplitSemantic {
    let status = match plan.readiness.semantic_status() {
        Some(status) => status.clone(),
        None => crate::commands::data_search::DataSemantic::current(ctx)
            .map_or_else(SemanticIndexStatus::ready, |data| data.status()),
    };
    if !matches!(status, SemanticIndexStatus::Ready { .. }) {
        return SplitSemantic::not_ready(ctx, status);
    }
    let Some(meaning) = meaning else {
        return SplitSemantic::from_gap(semantic_not_loaded_gap());
    };
    let query_vector = match embed_query_for_data(prose, ctx, &meaning) {
        Ok(vector) => vector,
        Err(error) => return SplitSemantic::from_gap(semantic_embed_gap(&error)),
    };
    let fetch_limit = SEMANTIC_ENUMERATION_LIMIT.saturating_add(1);
    let ann_cost = telemetry::CostPhase::start("ann");
    let (mut results, checkout_gaps) = data_meaning_search(
        &meaning,
        &query_vector,
        fetch_limit,
        &folder_scope::candidates(project_root, include_tests),
    );
    if ctx.shared_artifacts_read_only() {
        results.retain(|result| result.file.is_file());
    }
    let more_available = results.len() > SEMANTIC_ENUMERATION_LIMIT;
    drop(ann_cost);
    results.truncate(SEMANTIC_ENUMERATION_LIMIT);
    SplitSemantic {
        results,
        more_available,
        status: checkout_gaps
            .as_ref()
            .map_or("ready", CheckoutSemanticGaps::status),
        gap: None,
        served: true,
        query_vector: Some(query_vector),
        not_ready: None,
        checkout_gaps,
        data_meaning: Some(meaning),
        off: None,
    }
}

/// Each given file's best chunk cosine with the query, from the resident
/// semantic index, or from the data layer's meaning plane `data` when it
/// served the lane. A file with no indexed chunk, or an index that stayed
/// busy, is absent.
fn file_cosines(
    ctx: &AppContext,
    query_vector: &[f32],
    paths: &[PathBuf],
    data: Option<&crate::commands::data_search::DataMeaning>,
) -> HashMap<PathBuf, f32> {
    use crate::commands::data_search::MeaningIndex;
    let guard;
    let index = match data {
        Some(meaning) => MeaningIndex::Data(meaning),
        None => {
            let Some(read) =
                try_read_with_budget(ctx.semantic_index(), INTERACTIVE_ARTIFACT_READ_BUDGET)
            else {
                return HashMap::new();
            };
            guard = read;
            let Some(index) = guard.as_ref() else {
                return HashMap::new();
            };
            MeaningIndex::Snapshot(index)
        }
    };
    paths
        .iter()
        .filter_map(|path| {
            index
                .best_file_score(query_vector, path)
                .map(|score| (path.clone(), score))
        })
        .collect()
}

/// The reply `status` of a split request, in the words a query-only reply
/// uses for the same lane state: `building` while the semantic index builds,
/// `partial` while it re-embeds a large batch (`refreshing`) or while the
/// pattern ran as a bounded scan for lack of a trigram index, and otherwise
/// `ready`, with `complete` carrying any gap.
fn split_reply_status(semantic_status: &str, lexical_ready: bool) -> &'static str {
    match semantic_status {
        "building" => "building",
        "refreshing" => "partial",
        _ if !lexical_ready => "partial",
        _ => "ready",
    }
}

/// Serve a request carrying both `query` and `pattern` (see `split_query`).
/// Returns the plan actually run, with lanes that could not serve removed.
#[allow(clippy::too_many_arguments)]
fn handle_split_search<'a>(
    req: &RawRequest,
    ctx: &AppContext,
    page_request: paging::ValidatedPageRequest,
    extensions: &dyn extensions::SearchExtensions,
    mut plan: extensions::LanePlan<'a>,
    project_root: &Path,
    prose: &str,
    pattern: &str,
    compiled: &pattern_compile::CompiledPattern,
    include_tests: bool,
    external: Option<&external_pattern::Corpus<'_>>,
    pattern_page: Option<&mut Option<ChildPatternPage>>,
) -> (extensions::LanePlan<'a>, Response) {
    let lexical_ready = if external.is_some() {
        true
    } else {
        search_index_ready(ctx)
    };
    let patterns = match external {
        Some(corpus) => {
            split_query::PatternList::from_collection(corpus.matches(), project_root, pattern)
        }
        None => {
            match collect_pattern_list(req, ctx, project_root, compiled, include_tests, pattern) {
                Ok(patterns) => patterns,
                Err(response) => return (plan, response),
            }
        }
    };
    if search_cancellation_requested() {
        return (plan, cancelled_search_response(req));
    }
    let semantic = match external {
        Some(corpus) => corpus.semantic_results(ctx, prose, include_tests, &plan),
        None => split_semantic_results(ctx, prose, include_tests, project_root, &plan),
    };
    if search_cancellation_requested() {
        return (plan, cancelled_search_response(req));
    }
    if let Some(meaning) = &semantic.data_meaning {
        meaning.note_read(&req.id);
    }
    let serves = |lane: &SearchLaneKind| match lane {
        SearchLaneKind::Lexical => lexical_ready,
        SearchLaneKind::Semantic => semantic.served,
        _ => true,
    };
    plan.selected_lanes.retain(serves);
    plan.executed_callbacks.retain(serves);

    let definition_paths = patterns
        .selective_definitions()
        .into_iter()
        .map(|definition| definition.path.clone())
        .collect::<Vec<_>>();
    let definition_cosines = semantic
        .query_vector
        .as_deref()
        .map(|vector| match external {
            Some(corpus) => corpus.cosines(ctx, vector, &definition_paths),
            None => file_cosines(
                ctx,
                vector,
                &definition_paths,
                semantic.data_meaning.as_deref(),
            ),
        })
        .unwrap_or_default();
    let top_cosine = semantic.results.first().map(|result| result.score);
    let input = SplitEngineInput {
        patterns: &patterns,
        identity: split_query::SplitListIdentity {
            pattern: pattern.to_string(),
            case_insensitive: false,
        },
        definition_cosines,
        top_cosine,
    };
    let mut ranked = match run_engine_ranking(
        &req.id,
        ctx,
        project_root,
        prose,
        prose,
        include_tests,
        semantic.results,
        page_request,
        extensions,
        &plan,
        external.map(|corpus| (corpus.index.as_ref(), &corpus.generation)),
        Some(&input),
    ) {
        Ok(ranked) => ranked,
        Err(error) => {
            return (
                plan,
                Response::error(&req.id, "search_engine_failed", error),
            );
        }
    };
    if external.is_some() || ctx.shared_artifacts_read_only() {
        ranked.results.retain(|result| result.file.is_file());
    }
    // A lane that was not ready is worded now: a borrowed-index notice names
    // how many files the exact pass matched, as in a query-only reply.
    let semantic_gap = match semantic.not_ready.as_ref() {
        Some(status) => semantic_lane_state(
            ctx,
            semantic_status_label(status),
            status,
            ranked.exact_match_files,
        )
        .opening_line(),
        None if external.is_some() && semantic.status == "building" => {
            Some(borrowed_semantic_loading_notice(ranked.exact_match_files))
        }
        None => semantic.gap.clone(),
    };
    let prose_found = ranked.prose_found.take().unwrap_or_default();
    let placements = ranked.split_placements.take().unwrap_or_default();
    let supports = placements
        .iter()
        .filter_map(|placement| {
            placement
                .supports
                .as_ref()
                .map(|host| (placement.path.clone(), host.clone()))
        })
        .collect::<HashMap<_, _>>();
    let pattern_found = patterns.paths();
    let snippets_incomplete =
        enrich_snippets_from_source_with_context(&mut ranked.results, project_root, Some(ctx));
    let more_available = ranked.more_available || semantic.more_available;
    let display_root = external.map(|_| absolute_display_root(project_root));
    let (mut text, rendered_results) = format_ranked_text_counted(
        &ranked.results,
        display_root.as_deref().unwrap_or(project_root),
        more_available,
        snippets_incomplete,
        Some(ctx),
        None,
    );
    disclose_excluded_test_match(ranked.excluded_test_name_match, &mut text);
    let summary = patterns.summary(&prose_found);
    let mut header = vec![summary.line(
        &patterns.pattern,
        display_root.as_deref().unwrap_or(project_root),
    )];
    if !lexical_ready {
        header.push(
            "[lexical lane unavailable: the trigram index is not ready; the pattern ran as a bounded scan]"
                .to_string(),
        );
    }
    if let Some(gap) = semantic_gap.as_deref() {
        // Worded by the same functions as a query-only reply, so the same
        // semantic lane state reads the same in both.
        header.push(gap.to_string());
    }
    text = format!("{}\n\n{text}", header.join("\n"));
    if let Some(line) = ranked.confidence_line {
        text.push_str("\n\n");
        text.push_str(line);
    }
    let mut extras = serde_json::Map::new();
    crate::list_surfaces::search::attach_projected_search_envelope(
        &mut extras,
        &ranked.results_list_envelope,
    );
    extras.insert("structuredContent".to_string(), ranked.structured_content);
    extras.insert(
        "rendered_results".to_string(),
        serde_json::json!(rendered_results),
    );
    extras.insert("pattern".to_string(), serde_json::json!(pattern));
    if std::env::var_os("AFT_SEARCH_SPLIT_TRACE").is_some() {
        // Benchmark diagnostics: where each leading entry of the first block
        // came from and what moved it.
        let display = |path: &Path| {
            path.strip_prefix(project_root)
                .unwrap_or(path)
                .display()
                .to_string()
        };
        let trace = placements
            .iter()
            .take(20)
            .map(|placement| {
                serde_json::json!({
                    "path": display(&placement.path),
                    "base_position": placement.base_position,
                    "anchor_bonus": placement.anchor_bonus,
                    "admitted": placement.admitted,
                    "supports": placement.supports.as_deref().map(display),
                    "score": placement.score,
                })
            })
            .collect::<Vec<_>>();
        let alternatives = patterns
            .alternatives
            .iter()
            .map(|alternative| {
                serde_json::json!({
                    "text": alternative.text,
                    "matched_files": alternative.matched_files,
                    "selective": alternative.is_selective(),
                    "definitions": alternative
                        .definitions
                        .iter()
                        .take(split_query::MAX_PLACED_DEFINITIONS)
                        .map(|definition| format!(
                            "{}:{} {}",
                            display(&definition.path),
                            definition.line,
                            definition.name
                        ))
                        .collect::<Vec<_>>(),
                })
            })
            .take(split_query::MAX_PLACED_DEFINITIONS)
            .collect::<Vec<_>>();
        extras.insert(
            "split_trace".to_string(),
            serde_json::json!({ "placements": trace, "alternatives": alternatives }),
        );
    }
    // The same sites, in the same order, as the summary line names.
    let definition_sites = summary
        .sites
        .iter()
        .map(|(file, line)| {
            serde_json::json!({
                "file": file.display().to_string(),
                "line": line,
            })
        })
        .collect::<Vec<_>>();
    extras.insert(
        "pattern_summary".to_string(),
        serde_json::json!({
            "files_matched": summary.files,
            "also_found_by_query": summary.overlap,
            "definition_files": definition_sites.len(),
            "definition_sites": definition_sites.into_iter().take(3).collect::<Vec<_>>(),
            "examination_capped": patterns.examination.capped,
            "files_examined": patterns.examination.files_examined,
            "candidate_files": patterns.examination.candidate_files,
            "alternatives": patterns
                .alternatives
                .iter()
                .map(|alternative| serde_json::json!({
                    "text": alternative.text,
                    "matched_files": alternative.matched_files,
                    "definition_files": alternative.definitions.len(),
                    "selective": alternative.is_selective(),
                }))
                .collect::<Vec<_>>(),
        }),
    );
    let project_index = external.is_none();
    trailer::certify_pattern_coverage(ctx, patterns.coverage_complete, project_index, &mut extras);
    disclose_missing_on_disk(ranked.missing_on_disk, &mut text, &mut extras);
    disclose_index_gaps(&ranked.index_disclosures, &mut text, &mut extras);
    let gaps_unrelated = semantic
        .checkout_gaps
        .as_ref()
        .is_some_and(|gaps| gaps.disclose(ctx, req, &ranked.results, &mut text, &mut extras));
    meaning_off::record(&mut extras, semantic.off);
    let otherwise_partial = (!semantic.served && semantic.off.is_none())
        || semantic_gap.is_some()
        || !lexical_ready
        || !ranked.index_disclosures.is_empty()
        || patterns.examination.capped;
    // `status` uses the query-only words for the same lane state (see
    // `split_reply_status`); `complete` is false whenever any input was
    // bounded or a lane did not serve.
    let complete = !otherwise_partial && semantic.checkout_gaps.is_none();
    let results = ranked
        .results
        .iter()
        .map(|result| {
            let mut value = result_to_json(result);
            if let Some(object) = value.as_object_mut() {
                object.insert(
                    "matched_by".to_string(),
                    serde_json::json!(split_query::matched_by(
                        &result.file,
                        &pattern_found,
                        &prose_found
                    )),
                );
                if let Some(host) = supports.get(&result.file) {
                    // A definition the pattern named, admitted for its own
                    // relevance and placed after the query result it supports.
                    object.insert(
                        "supports".to_string(),
                        serde_json::json!(host.display().to_string()),
                    );
                }
            }
            value
        })
        .collect();
    if let Some(page) = pattern_page {
        *page = Some(ChildPatternPage::Split(split_query::ChildPage {
            summary,
            results: ranked.results,
            snippets_incomplete,
        }));
    }
    let mut response = search_response(
        req,
        SearchResponseParts {
            query: prose,
            interpreted_as: "split",
            query_kind: "split",
            semantic_status: semantic.status,
            status: split_reply_status(semantic.status, lexical_ready),
            complete,
            text,
            results,
            more_available,
            engine_capped: ranked.engine_capped || patterns.examination.capped,
            fully_degraded: false,
            warnings: Vec::new(),
            extras,
        },
    );
    response.notices.search_gaps_unrelated = gaps_unrelated && !otherwise_partial;
    (plan, response)
}

/// Status of the two index lanes `aft_search` ranks over, taken from the
/// shared engine observation. Labelling only: nothing here reads or changes
/// ranking, and observing never starts a build.
struct SearchLaneStatus {
    trigram: IndexObservation,
    semantic: IndexObservation,
    /// Whether observing started a reload of an evicted semantic index or
    /// released views-on lane.
    semantic_reload_started: bool,
}

impl SearchLaneStatus {
    /// `trigram_ready` is the readiness this request already waited for, so a
    /// load that finished inside the request's wait budget counts as ready.
    fn observe(ctx: &AppContext, trigram_ready: bool) -> Self {
        Self {
            trigram: trailer::observe_trigram(ctx, trigram_ready),
            semantic: observed_index_status(ctx, ctx, IndexPlane::Semantic),
            semantic_reload_started: false,
        }
    }

    fn observe_current(ctx: &AppContext) -> Self {
        Self {
            trigram: observed_index_status(ctx, ctx, IndexPlane::Trigram),
            semantic: observed_index_status(ctx, ctx, IndexPlane::Semantic),
            semantic_reload_started: false,
        }
    }

    fn lanes_json(&self) -> serde_json::Value {
        serde_json::json!({
            "trigram": self.trigram.consumer_json(),
            "semantic": self.semantic.consumer_json(),
        })
    }

    fn text(&self, ctx: &AppContext, worker: bool) -> String {
        [("trigram", &self.trigram), ("semantic", &self.semantic)]
            .into_iter()
            .map(|(name, lane)| {
                if name == "semantic"
                    && !lane.is_ready()
                    && lane.effective != IndexEffective::Off
                    && !lane.disk_paused()
                    && !lane.git_identity_unavailable()
                {
                    let backend = ctx.semantic_backend_health_snapshot();
                    if !backend.available && backend.paused_until_ms.is_some() {
                        return trailer::paused_backend_detail(&backend);
                    }
                }
                if name == "semantic"
                    && lane.effective == IndexEffective::Unavailable
                    && lane.unavailable_reason.as_deref()
                        == Some(crate::feature_status::cause::RUNTIME_NOT_OBSERVED)
                {
                    return trailer::semantic_not_observed(worker).into();
                }
                let state = lane.readiness_label();
                let state = if name == "semantic" {
                    // Prefer the current semantic index status over the stored snapshot.
                    let snapshot = ctx.semantic_index_status();
                    let status = crate::commands::data_search::DataSemantic::probe(ctx)
                        .map(|data| data.status())
                        .or_else(|| snapshot.try_read().ok().map(|status| status.clone()));
                    match status.as_ref() {
                        Some(SemanticIndexStatus::Ready { refreshing, .. })
                            if !refreshing.is_empty() && lane.is_ready() && !lane.disk_paused() =>
                        {
                            "refreshing (previous generation serving)".to_string()
                        }
                        Some(SemanticIndexStatus::Building {
                            stage,
                            entries_done,
                            entries_total,
                            ..
                        }) if lane.effective == IndexEffective::Building => {
                            match (stage.as_str(), entries_done, entries_total) {
                                ("waiting_for_onnx_runtime_download", _, _) => {
                                    "waiting for ONNX Runtime download".to_string()
                                }
                                (_, Some(done), Some(total)) if *total > 0 => {
                                    format!("building {}%", done.saturating_mul(100) / total)
                                }
                                ("loading_artifacts", _, _) => "loading".to_string(),
                                _ => state,
                            }
                        }
                        _ => state,
                    }
                } else {
                    state
                };
                format!("{name}: {state}")
            })
            .chain(
                (self.trigram.disk_paused() || self.semantic.disk_paused())
                    .then(|| crate::feature_status::disk_pause_detail(ctx))
                    .flatten(),
            )
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn omitted_lanes(&self) -> Vec<&'static str> {
        [("trigram", &self.trigram), ("semantic", &self.semantic)]
            .into_iter()
            .filter(|(_, lane)| !lane.is_ready())
            .map(|(name, _)| name)
            .collect()
    }

    fn attach_labels(&self, response: &mut Response, ctx: &AppContext, req: &RawRequest) {
        let Some(data) = response.data.as_object_mut() else {
            return;
        };
        match crate::commands::data_search::DataSemantic::probe(ctx) {
            Some(semantic) => {
                if let Some((summary, rows, reason)) = semantic
                    .serving()
                    .and_then(|meaning| meaning.skipped_chunks())
                {
                    disclose_skipped_chunks(data, &summary, rows, reason);
                }
            }
            None => {
                if let Ok(index) = ctx.semantic_index().try_read() {
                    if let Some(index) = index.as_ref() {
                        disclose_skipped_semantic_rows(data, index);
                    }
                }
            }
        }
        // The lanes are observed after the answer was built, so on their own
        // they say whether an index is usable now, not what served this
        // answer. The answer records that itself: results read from files
        // directly (`fully_degraded`) and a semantic lane that failed for this
        // query. A lane label never calls a lane ready that did not serve.
        let read_files_directly = data
            .get("fully_degraded")
            .and_then(serde_json::Value::as_bool)
            == Some(true);
        // A reply that opens with the bounded-walk disclosure says it read
        // files directly because the trigram index was still loading.
        let walk_disclosed = data
            .get("text")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|text| text.starts_with(TRIGRAM_BUILDING_BOUNDED_WALK_DISCLOSURE));
        // An answer read from files directly did not use the trigram index,
        // even when its load finished while the files were read: report the
        // lane as still building, in the labels and in `lanes` alike.
        let trigram_unused = (read_files_directly || walk_disclosed) && self.trigram.is_ready();
        let relabelled;
        let lanes = if trigram_unused {
            relabelled = Self {
                trigram: IndexObservation::building(),
                semantic: self.semantic.clone(),
                semantic_reload_started: self.semantic_reload_started,
            };
            &relabelled
        } else {
            self
        };
        // The disclosure already says why the index was not used; any other
        // such reply says it in the trigram label.
        let trigram_label =
            (trigram_unused && !walk_disclosed).then_some(TRIGRAM_READ_FILES_DIRECTLY);
        let semantic_query_failure = data
            .get(SEMANTIC_QUERY_FAILURE_KEY)
            .and_then(serde_json::Value::as_str)
            .filter(|_| self.semantic.is_ready())
            .map(|reason| SEMANTIC_UNAVAILABLE_FOR_QUERY.replace("{reason}", reason));
        // Runtime readiness means the resident index can be queried, not that
        // this query covered the checkout. Do not contradict its named gaps
        // with a later, generic `semantic: ready` footer.
        let gaps_unrelated = &mut response.notices.search_gaps_unrelated;
        let semantic_label =
            semantic_query_failure.or_else(|| checkout_gaps::lane_label(data, gaps_unrelated));
        let off = meaning_off::of_reply(data, &self.semantic);
        let labels = lanes.text(ctx, req.worker_session());
        let labels = labels
            .lines()
            .filter(|line| off.is_none() || !line.starts_with("semantic:"))
            .map(|line| {
                if line.starts_with("semantic:") {
                    semantic_label.as_deref().unwrap_or(line)
                } else if line.starts_with("trigram:") {
                    trigram_label.unwrap_or(line)
                } else {
                    line
                }
            })
            .map(str::to_string)
            .collect::<Vec<_>>();
        if let Some(off) = off {
            meaning_off::attach(data, req.session(), off, &labels);
        } else if let Some(text) = data.get_mut("text") {
            if let Some(current) = text.as_str() {
                *text = serde_json::json!(format!("{current}\n{}", labels.join("\n")));
            }
        }
        data.insert("lanes".to_string(), lanes.lanes_json());
        trailer::withhold_paused_coverage(data, &lanes.trigram);
        data.insert(
            "omitted_lanes".to_string(),
            serde_json::json!(lanes.omitted_lanes()),
        );
        data.insert("enrichment".to_string(), callgraph_enrichment_json(ctx));
    }
}

fn disclose_skipped_semantic_rows(
    data: &mut serde_json::Map<String, serde_json::Value>,
    index: &SemanticIndex,
) {
    let Some(summary) = index.skipped_chunks_summary() else {
        return;
    };
    disclose_skipped_chunks(
        data,
        &summary,
        index.skipped_rows(),
        index.skipped_chunk_reason(),
    );
}

/// Marks a reply partial for `rows` chunks the embedder skipped, with
/// `summary` naming them and `reason` saying why.
fn disclose_skipped_chunks(
    data: &mut serde_json::Map<String, serde_json::Value>,
    summary: &str,
    rows: usize,
    reason: crate::semantic_index::SemanticSkipReason,
) {
    append_reply_paragraph(data, summary);
    data.insert("complete".to_string(), serde_json::json!(false));
    data.insert("status".to_string(), serde_json::json!("partial"));
    data.insert("semantic_status".to_string(), serde_json::json!("partial"));
    let gap = data
        .entry("semantic_gap")
        .or_insert_with(|| serde_json::json!({}));
    if let Some(gap) = gap.as_object_mut() {
        gap.insert("skipped_chunks".to_string(), serde_json::json!(rows));
        gap.insert("reason".to_string(), serde_json::json!(reason));
        gap.insert("summary".to_string(), serde_json::json!(summary));
    }
}

/// Whether search results carry callgraph (blast-radius) enrichment. When the
/// callgraph cannot serve it, the enrichment is explicitly omitted with the
/// callgraph index status and the analysis code, never silently absent.
fn callgraph_enrichment_json(ctx: &AppContext) -> serde_json::Value {
    if warm_callgraph(ctx).is_some() {
        return serde_json::json!({
            "status": "applied",
            "code": serde_json::Value::Null,
            "index": IndexObservation::ready().consumer_json(),
        });
    }
    let observation = match observed_index_status(ctx, ctx, IndexPlane::Callgraph) {
        // Resident but mid-refresh: enrichment waits for the refresh.
        observation if observation.is_ready() => IndexObservation::building(),
        observation => observation,
    };
    let code = match observation.effective {
        IndexEffective::Off => "callgraph_off",
        IndexEffective::Building => "callgraph_building",
        IndexEffective::Ready | IndexEffective::Unavailable => "callgraph_unavailable",
    };
    serde_json::json!({
        "status": "omitted",
        "code": code,
        "index": observation.consumer_json(),
        "edges": serde_json::Value::Null,
    })
}

fn attach_search_execution_metadata(
    response: &mut Response,
    plan: &extensions::LanePlan<'_>,
    embedding_counts: crate::search_b2::embed_counter::EmbedCounts,
) {
    let Some(data) = response.data.as_object_mut() else {
        return;
    };
    let structured = data
        .entry("structuredContent".to_string())
        .or_insert_with(|| serde_json::json!({}));
    let Some(structured) = structured.as_object_mut() else {
        return;
    };
    let extension_plan = serde_json::to_value(plan).unwrap_or_else(|_| serde_json::json!({}));
    let structured_plan = structured
        .entry("plan".to_string())
        .or_insert_with(|| extension_plan.clone());
    if let (Some(structured_plan), Some(extension_plan)) =
        (structured_plan.as_object_mut(), extension_plan.as_object())
    {
        structured_plan.insert(
            "selected_lanes".to_string(),
            serde_json::json!(plan.selected_lanes),
        );
        for (key, value) in extension_plan {
            structured_plan
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
        structured_plan.insert(
            "embedding_calls".to_string(),
            serde_json::json!(embedding_counts.requested),
        );
        structured_plan.insert(
            "embedding_cache_hits".to_string(),
            serde_json::json!(embedding_counts.cache_hits),
        );
        structured_plan.insert(
            "live_embed_calls".to_string(),
            serde_json::json!(embedding_counts.live_calls),
        );
    }
    structured.insert(
        "search".to_string(),
        serde_json::json!({
            "embedding_calls": embedding_counts.requested,
            "embedding_cache_hits": embedding_counts.cache_hits,
            "live_embed_calls": embedding_counts.live_calls,
        }),
    );
}

fn handle_semantic_search_inner(
    req: &RawRequest,
    ctx: &AppContext,
    page_request: paging::ValidatedPageRequest,
    extensions: &dyn extensions::SearchExtensions,
    engine_plan: &extensions::LanePlan<'_>,
    external_root: Option<&Path>,
    allow_disk_fallback: bool,
) -> Response {
    if search_cancellation_requested() {
        return cancelled_search_response(req);
    }
    let mut params = match serde_json::from_value::<SemanticSearchParams>(req.params.clone()) {
        Ok(params) => params,
        Err(error) => {
            return Response::error(
                &req.id,
                "invalid_request",
                format!("semantic_search: invalid params: {error}"),
            );
        }
    };

    if params.query.trim().is_empty() {
        return Response::error(&req.id, "invalid_request", "query must be non-empty");
    }

    // Quoting is part of QueryFacts and remains visible to the plan hook. Only
    // the code-literal execution route removes its balanced delimiter pair.
    if engine_plan.shape == SearchShape::CodeLiteral {
        params.query = strip_surrounding_quotes(&params.query).to_owned();
        if params.query.trim().is_empty() {
            return Response::error(&req.id, "invalid_request", "query must be non-empty");
        }
    }

    let top_k = page_request.top_k();
    params.top_k = top_k;
    params.offset = page_request.offset();
    let project_root = grep_executor::project_root(ctx);
    let shape = query_shape::classify(&params.query);
    // A repository outside the project with no checkout in the index store
    // is answered by a bounded scan of its files, with a disclosure.
    if let Some(external_root) = external_root {
        return handle_external_unindexed_fallback(req, ctx, &params, top_k, &shape, external_root);
    }
    // An unsettled artifact identity prevents index reads; use bounded grep instead.
    if let Some(reason) = ctx.artifact_identity_provisional_reason() {
        return semantic_unavailable_grep_fallback_response(
            req,
            ctx,
            &params,
            &shape,
            "unavailable",
            reason,
            "identity provisional",
            false,
            false,
            Vec::new(),
            &project_root,
            top_k,
        );
    }
    // With the data layer's meaning plane serving the lane, the reply
    // reports the status the readiness sample saw for it, the one the plan
    // was made from, and never today's index status.
    let data_semantic = crate::commands::data_search::DataSemantic::current(ctx);
    let semantic_status_snapshot = if let Some(data) = &data_semantic {
        engine_plan
            .readiness
            .semantic_status()
            .cloned()
            .unwrap_or_else(|| data.status())
    } else {
        match try_read_with_budget(
            ctx.semantic_index_status(),
            INTERACTIVE_ARTIFACT_READ_BUDGET,
        ) {
            Some(status) => status.clone(),
            None => {
                return artifact_contention_fallback_response(
                    req,
                    ctx,
                    &params,
                    &shape,
                    &project_root,
                    top_k,
                    SEMANTIC_STATUS_BUSY,
                );
            }
        }
    };
    // The readiness sample can see the semantic lane in a state the shared
    // status does not show: a views-on checkout lane still loading, failed to
    // load, or unable to build its index for the installed snapshot, while
    // the shared status reads ready. The plan then has no semantic lane, so
    // the reply reports the sampled state, not the shared `ready`. When the
    // lane itself is loaded, its footer also says it was unavailable for this
    // query.
    let sampled = (data_semantic.is_none()
        && matches!(semantic_status_snapshot, SemanticIndexStatus::Ready { .. }))
    .then(|| engine_plan.readiness.semantic_status())
    .flatten()
    .filter(|status| !matches!(status, SemanticIndexStatus::Ready { .. }))
    .cloned();
    let checkout_failure = match &sampled {
        Some(SemanticIndexStatus::Failed(reason)) => Some(reason.clone()),
        _ => None,
    };
    let semantic_status_snapshot = sampled.unwrap_or(semantic_status_snapshot);
    let mut warnings = Vec::new();

    let lexical_ready = search_index_ready(ctx);
    // Ordinary roots retain the index-lane refusal policy. Parent children
    // may still be warming their first indexes, so their reader engines use
    // the existing bounded exact/lexical fallback instead.
    let lanes = SearchLaneStatus::observe(ctx, lexical_ready);
    if !allow_disk_fallback {
        if let Some(refusal) = lanes.refusal(req, ctx) {
            return refusal;
        }
    }
    // Observing the lanes reloads a semantic index that idle eviction took,
    // or restarts a views-on lane it released. The reload rewrites the shared
    // status, which this request read before; report the reloading lane's
    // status, not the `ready` the evicted lane left behind.
    let semantic_status_snapshot = if lanes.semantic_reload_started
        && matches!(semantic_status_snapshot, SemanticIndexStatus::Ready { .. })
    {
        try_read_with_budget(
            ctx.semantic_index_status(),
            INTERACTIVE_ARTIFACT_READ_BUDGET,
        )
        .map(|status| status.clone())
        .unwrap_or(semantic_status_snapshot)
    } else {
        semantic_status_snapshot
    };
    let semantic_status = semantic_status_label(&semantic_status_snapshot);
    let declaration = crate::search_b2::router::declaration_name(public_query(req)).is_some();
    let mode = choose_mode(
        &params.query,
        &shape,
        lexical_ready,
        declaration,
        &mut warnings,
    );
    let response = if lexical_ready
        && mode != SearchMode::Regex
        && !engine_plan.contains(SearchLaneKind::Semantic)
    {
        handle_engine_only_search(
            req,
            ctx,
            &params,
            &shape,
            semantic_status,
            &semantic_status_snapshot,
            warnings,
            &project_root,
            page_request,
            extensions,
            engine_plan,
        )
    } else {
        match mode {
            SearchMode::Regex | SearchMode::Literal => handle_grep_search(
                req,
                ctx,
                &params.query,
                params.offset,
                top_k,
                &shape,
                mode,
                semantic_status,
                warnings,
                &project_root,
                params.include_tests,
                page_request,
                extensions,
                engine_plan,
                None,
                None,
                None,
            ),
            SearchMode::Semantic | SearchMode::Hybrid => handle_semantic_or_hybrid_search(
                req,
                ctx,
                params,
                top_k,
                shape,
                mode,
                lexical_ready,
                semantic_status_snapshot,
                semantic_status,
                warnings,
                &project_root,
                page_request,
                extensions,
                engine_plan,
            ),
        }
    };
    match checkout_failure {
        Some(reason) => with_semantic_query_failure(response, reason, None),
        None => response,
    }
}

fn append_reply_paragraph(data: &mut serde_json::Map<String, serde_json::Value>, paragraph: &str) {
    let text = data
        .get("text")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let text = if text.is_empty() {
        paragraph.to_string()
    } else {
        format!("{text}\n\n{paragraph}")
    };
    data.insert("text".to_string(), serde_json::json!(text));
}

/// Bounded lexical scan of an external target when no AFT index is available.
fn handle_external_unindexed_fallback(
    req: &RawRequest,
    ctx: &AppContext,
    params: &SemanticSearchParams,
    top_k: usize,
    shape: &QueryShape,
    external_root: &Path,
) -> Response {
    let borrow_metadata = ExternalBorrowMetadata::default();
    let display_root = absolute_display_root(external_root);
    let folder = folder_scope::folder();
    let searched = folder.as_deref().unwrap_or(external_root);
    let file = folder_scope::file();
    // Keep source-first ordering for identifier queries over a folder. A
    // named file needs no walk or ignore rules, so scan it directly below.
    if let Some(terms) =
        external_exact::IdentifierTerms::from_query(&params.query, public_query(req))
            .filter(|_| file.is_none())
    {
        let outcome = external_exact::sweep(
            external_root,
            &terms,
            None,
            params.include_tests,
            Instant::now() + grep_executor::fallback_walk_budget(),
            |path| folder_scope::can_read_external_member(req, ctx, path),
        );
        if search_cancellation_requested() {
            return cancelled_search_response(req);
        }
        let reply = external_exact::reply(
            &outcome,
            &terms,
            searched,
            &display_root,
            params.offset,
            top_k,
        );
        return external_fallback_response(
            req,
            params,
            shape,
            external_root,
            ExternalFallbackBody {
                results: reply.results,
                text: reply.text,
                walk_truncated: !outcome.fully_covered(),
                more_available: reply.more_available,
                engine_capped: false,
                // Every file was read from disk, so the answer is not marked
                // degraded even though no index was used.
                fully_degraded: false,
                envelope: reply.envelope,
                exact_sweep: Some(reply.summary),
            },
        );
    }
    let compiled = match pattern_compile::compile(
        &params.query,
        CompileOpts {
            literal: true,
            ..CompileOpts::default()
        },
    ) {
        CompileResult::Ok(compiled) => compiled,
        CompileResult::InvalidPattern { message, .. } => {
            return Response::error_with_data(
                &req.id,
                "invalid_pattern",
                message,
                external_response_extras(external_root, &borrow_metadata),
            );
        }
        CompileResult::UnsupportedSyntax { feature, .. } => {
            return Response::error_with_data(
                &req.id,
                "unsupported_pattern",
                format!(
                    "Pattern uses regex syntax not supported by AFT's engine: {feature}. Rewrite without {feature} or use grep for explicit regex control."
                ),
                external_response_extras(external_root, &borrow_metadata),
            );
        }
    };

    let target = file.as_deref().unwrap_or(external_root);
    let path_value = serde_json::json!(target.to_string_lossy());
    let scope = match grep_executor::resolve_grep_scope(
        ctx,
        Some(&path_value),
        top_k,
        &req.id,
        req.session(),
        ctx,
    ) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let grep_params = grep_executor::GrepParams {
        include: Vec::new(),
        exclude: Vec::new(),
        max_results: top_k,
        path_exclusion: grep_path_exclusion(params.include_tests || file.is_some()),
    };
    let result = waits::timed(waits::SearchWait::Grep, || {
        folder_scope::grep(ctx, &compiled, &scope, &grep_params)
    });
    if search_cancellation_requested() {
        return cancelled_search_response(req);
    }

    let result_values = result
        .matches
        .iter()
        .map(|grep_match| grep_match_to_json(grep_match, "literal"))
        .collect::<Vec<_>>();
    let more_available =
        result.walk_truncated || result.truncated || result.total_matches > result.matches.len();
    // No index exists, so nothing could rank this query; say so plainly,
    // with how much of the project the scan for its literal text covered.
    let text = unindexed_scan_text(&result, &display_root, searched, &params.query);
    let envelope = fallback_search_envelope(
        result_values.len(),
        more_available,
        result.engine_capped,
        result.walk_truncated || result.skipped_foreign_mounts > 0,
    );
    external_fallback_response(
        req,
        params,
        shape,
        external_root,
        ExternalFallbackBody {
            results: result_values,
            text,
            walk_truncated: result.walk_truncated,
            more_available,
            engine_capped: result.engine_capped,
            // The reply text states the scan's coverage in plain words.
            fully_degraded: false,
            envelope,
            exact_sweep: None,
        },
    )
}

/// Results of an external search that had no usable borrowed index.
struct ExternalFallbackBody {
    results: Vec<serde_json::Value>,
    text: String,
    /// The scan stopped before covering the project.
    walk_truncated: bool,
    more_available: bool,
    engine_capped: bool,
    fully_degraded: bool,
    envelope: Option<ListEnvelope>,
    /// Coverage record of an identifier's exact-occurrence sweep.
    exact_sweep: Option<serde_json::Value>,
}

fn external_fallback_response(
    req: &RawRequest,
    params: &SemanticSearchParams,
    shape: &QueryShape,
    external_root: &Path,
    body: ExternalFallbackBody,
) -> Response {
    let text = body.text;

    let mut warnings = vec![format!(
        "No AFT index exists for {} — returning a bounded lexical scan (no semantic ranking). Open a session in that project for full indexed search.",
        aft_base::windows_path::display_path_text(folder_scope::folder().as_deref().unwrap_or(external_root))
    )];
    if body.walk_truncated {
        warnings.push(
            "Lexical scan stopped early (file-count or time budget reached); results may be incomplete.".to_string(),
        );
    }

    let mut extras = external_response_extras(external_root, &ExternalBorrowMetadata::default())
        .as_object()
        .cloned()
        .unwrap_or_default();
    if let Some(envelope) = &body.envelope {
        crate::list_surfaces::search::attach_projected_search_envelope(&mut extras, envelope);
    }
    if let Some(summary) = body.exact_sweep {
        extras.insert("exact_sweep".to_string(), summary);
    }
    search_response(
        req,
        SearchResponseParts {
            query: &params.query,
            interpreted_as: "literal",
            query_kind: query_kind_label(shape.kind),
            semantic_status: "external_unindexed",
            status: "ready",
            complete: !body.walk_truncated,
            text,
            results: body.results,
            more_available: body.more_available,
            engine_capped: body.engine_capped,
            fully_degraded: body.fully_degraded,
            warnings,
            extras,
        },
    )
}

fn stale_cli_snapshot_partial_response(
    mut response: Response,
    stale_cli_snapshot: bool,
) -> Response {
    if stale_cli_snapshot {
        response.data["complete"] = serde_json::Value::Bool(false);
        response.notices.search_gaps_unrelated = false;
    }
    response
}

fn external_response_extras(
    external_root: &Path,
    borrow_metadata: &ExternalBorrowMetadata,
) -> serde_json::Value {
    let mut extras = serde_json::json!({
        "external_root": external_root.display().to_string(),
        "borrowed": true,
        "drift_count": borrow_metadata.drift_count,
        "ignore_rules_differ": borrow_metadata.ignore_rules_differ,
        SUPPRESS_STATUS_BAR_FIELD: true,
    });
    if let (Some(reason), Some(object)) = (borrow_metadata.degraded_reason, extras.as_object_mut())
    {
        object.insert(
            "borrowed_index_degraded_reason".to_string(),
            serde_json::json!(reason),
        );
    }
    extras
}

fn absolute_display_root(root: &Path) -> PathBuf {
    root.join(".aft-external-display-root-nonprefix")
}

fn default_top_k() -> usize {
    DEFAULT_TOP_K
}

/// Read a whole source file as `std::fs::read` does, for a phase whose
/// file the request's set does not hold yet.
fn read_whole_source_file(
    path: &Path,
) -> std::io::Result<(Vec<u8>, Option<request_files::FileStat>)> {
    read_whole_source_file_at(path, crate::large_read::Site::SourceFile)
}

fn read_whole_source_file_at(
    path: &Path,
    site: crate::large_read::Site,
) -> std::io::Result<(Vec<u8>, Option<request_files::FileStat>)> {
    #[cfg(test)]
    crate::search_hot_path_measurements::record_file_read_path(path);
    request_files::read_whole_file_at(path, site)
}

fn choose_mode(
    query: &str,
    shape: &QueryShape,
    lexical_ready: bool,
    declaration: bool,
    warnings: &mut Vec<String>,
) -> SearchMode {
    if shape.kind == QueryKind::Regex && !declaration {
        return SearchMode::Regex;
    }
    if !declaration
        && shape.kind != QueryKind::NaturalLanguage
        && extracted_tokens_all_short(query, shape)
    {
        warnings.push(
            "Auto mode is using literal full-file scan for all-short exact tokens because the trigram index cannot rank tokens shorter than 3 chars.".to_string(),
        );
        return SearchMode::Literal;
    }
    if lexical_ready {
        SearchMode::Hybrid
    } else {
        warnings
            .push("Lexical trigram index is unavailable; using semantic search only.".to_string());
        SearchMode::Semantic
    }
}

fn handle_grep_search(
    req: &RawRequest,
    ctx: &AppContext,
    query: &str,
    offset: usize,
    top_k: usize,
    shape: &QueryShape,
    mode: SearchMode,
    semantic_status: &'static str,
    mut warnings: Vec<String>,
    project_root: &Path,
    include_tests: bool,
    page_request: paging::ValidatedPageRequest,
    extensions: &dyn extensions::SearchExtensions,
    engine_plan: &extensions::LanePlan<'_>,
    explicit: Option<&pattern_compile::CompiledPattern>,
    external: Option<&external_pattern::Corpus<'_>>,
    pattern_page: Option<&mut Option<ChildPatternPage>>,
) -> Response {
    // An explicit `pattern` is the agent's regex: it is never re-read as a
    // literal, and a pattern that matches nothing is reported as such rather
    // than re-run as prose.
    let explicit_pattern = explicit.is_some();
    let auto_regex = mode == SearchMode::Regex && !explicit_pattern;
    let mut effective_mode = mode;
    let compile_literal_fallback = || -> Result<_, Response> {
        match pattern_compile::compile(
            query,
            CompileOpts {
                literal: true,
                ..CompileOpts::default()
            },
        ) {
            CompileResult::Ok(compiled) => Ok(compiled),
            CompileResult::InvalidPattern { message, .. } => Err(Response::error_with_data(
                &req.id,
                "invalid_pattern",
                message,
                serde_json::json!({"pattern": query}),
            )),
            CompileResult::UnsupportedSyntax { feature, .. } => Err(Response::error_with_data(
                &req.id,
                "unsupported_pattern",
                format!(
                    "Pattern uses regex syntax not supported by AFT's engine: {feature}. Rewrite without {feature} or use grep for explicit regex control."
                ),
                serde_json::json!({"pattern": query, "feature": feature}),
            )),
        }
    };

    let compiled = match entry::grep_search_pattern(query, mode, explicit) {
        CompileResult::Ok(compiled) => compiled,
        CompileResult::InvalidPattern { message, .. } => {
            if auto_regex {
                warnings.push(auto_regex_literal_fallback_warning(
                    short_regex_compile_reason(&message),
                ));
                effective_mode = SearchMode::Literal;
                match compile_literal_fallback() {
                    Ok(compiled) => compiled,
                    Err(response) => return response,
                }
            } else {
                return Response::error_with_data(
                    &req.id,
                    "invalid_pattern",
                    message,
                    serde_json::json!({"pattern": query}),
                );
            }
        }
        CompileResult::UnsupportedSyntax { feature, .. } => {
            if auto_regex {
                warnings.push(auto_regex_literal_fallback_warning(format!(
                    "{feature} is not supported"
                )));
                effective_mode = SearchMode::Literal;
                match compile_literal_fallback() {
                    Ok(compiled) => compiled,
                    Err(response) => return response,
                }
            } else {
                return Response::error_with_data(
                    &req.id,
                    "unsupported_pattern",
                    format!(
                        "Pattern uses regex syntax not supported by AFT's engine: {feature}. Rewrite without {feature} or use grep for explicit regex control."
                    ),
                    serde_json::json!({"pattern": query, "feature": feature}),
                );
            }
        }
    };

    let literal = effective_mode == SearchMode::Literal;
    let fetch_limit = offset.saturating_add(top_k);
    // With a ready index, rank every file the trigram index admits before the
    // page is cut. Without one, the bounded grep scan below is all there is.
    let ranked = match external {
        Some(corpus) => Some(Ok(rank_regex_collection(
            corpus.matches(),
            project_root,
            query,
        ))),
        None => ranked_regex_route_result(ctx, project_root, &compiled, include_tests, query),
    };
    let ranked = match ranked {
        Some(Ok(ranked)) => Some(ranked),
        Some(Err(error)) => return Response::error(&req.id, "internal_error", error.to_string()),
        None => None,
    };
    let (mut result, ranked_files, examination_note, candidate_files) =
        if let Some((ranked, note)) = ranked {
            (
                ranked.summary,
                Some(ranked.files),
                note,
                ranked.candidate_files,
            )
        } else {
            let scope = match grep_executor::resolve_grep_scope(
                ctx,
                None,
                fetch_limit,
                &req.id,
                req.session(),
                ctx,
            ) {
                Ok(scope) => scope,
                Err(response) => return response,
            };
            let params = GrepParams {
                include: Vec::new(),
                exclude: Vec::new(),
                max_results: fetch_limit,
                path_exclusion: grep_path_exclusion(include_tests),
            };
            (
                waits::timed(waits::SearchWait::Grep, || {
                    folder_scope::grep(ctx, &compiled, &scope, &params)
                }),
                None,
                None,
                0,
            )
        };
    if result.index_sources_unavailable {
        return Response::error(&req.id, "internal_error", result.index_read_gaps.join("; "));
    }
    if result.fully_degraded {
        warnings.push(degraded_warning(ctx));
    }

    let result_source = if literal { "literal" } else { "regex" };
    if result.matches.is_empty()
        && result.index_read_gaps.is_empty()
        && search_index_ready(ctx)
        && !explicit_pattern
    {
        return zero_result_escalation_response(
            req,
            ctx,
            query,
            shape,
            effective_mode,
            semantic_status,
            warnings,
            include_tests,
            project_root,
            project_root,
            None,
            page_request,
            extensions,
            engine_plan,
            None,
        );
    }

    let ranked_total = ranked_files.as_ref().map(Vec::len);
    let interval_end = offset.saturating_add(top_k);
    let interval_has_more = if ranked_files.is_some() {
        // Every ranked file is already in hand, one result each; a deeper page
        // can only show those. A bound on the examination is disclosed
        // separately.
        result.matches.len() > interval_end
    } else {
        result.total_matches > interval_end || result.truncated
    };
    result.matches = result
        .matches
        .into_iter()
        .skip(offset)
        .take(top_k)
        .collect();
    let ranked_page: Option<Vec<regex_route::RankedFile>> =
        ranked_files.map(|files| files.into_iter().skip(offset).take(top_k).collect());
    let result_values = match &ranked_page {
        Some(page) => page
            .iter()
            .map(|file| ranked_file_to_json(file, result_source))
            .collect::<Vec<_>>(),
        None => result
            .matches
            .iter()
            .map(|grep_match| grep_match_to_json(grep_match, result_source))
            .collect::<Vec<_>>(),
    };
    let interpreted_as = interpreted_as_label(effective_mode);
    let bounded_walk = ranked_total.is_none() && regex_route::walk_hit_limit(&result);
    let building_fallback = semantic_status == "building"
        && matches!(
            result.index_status,
            IndexStatus::Building | IndexStatus::Fallback
        )
        && (!explicit_pattern || bounded_walk);
    let display_root = external.map(|_| absolute_display_root(project_root));
    let render_root = display_root.as_deref().unwrap_or(project_root);
    let mut text = regex_route::format_search_page(
        ranked_page.as_deref(),
        &result,
        render_root,
        interpreted_as,
        examination_note.as_deref(),
        explicit_pattern
            && result_values.is_empty()
            && offset == 0
            && result.index_read_gaps.is_empty(),
    );
    let mut extras = serde_json::Map::new();
    disclose_index_gaps(&result.index_read_gaps, &mut text, &mut extras);
    if building_fallback {
        let envelope = fallback_search_envelope(
            result_values.len(),
            interval_has_more,
            result.engine_capped,
            result.walk_truncated || result.skipped_foreign_mounts > 0,
        );
        // The trailer is not rendered here: the shared formatters append it
        // from the wire envelope below, and the contract keeps every trailer
        // on that one path so no tool can print it twice or word it differently.
        if result.index_status == IndexStatus::Building && bounded_walk {
            text = format!("{TRIGRAM_BUILDING_BOUNDED_WALK_DISCLOSURE}\n\n{text}");
        }
        if let Some(envelope) = envelope {
            extras.insert(
                crate::list_surfaces::search::SEARCH_WIRE_KEY.to_string(),
                serde_json::json!(envelope),
            );
        }
        extras.insert("lexical_only_fallback".to_string(), serde_json::json!(true));
        extras.insert("semantic_unavailable".to_string(), serde_json::json!(true));
    } else if let Some(envelope) = match &ranked_total {
        // Every matching file was ranked before the page was cut, so the
        // total number of results (one per file) is known exactly.
        Some(total) if interval_has_more && !result.engine_capped => {
            crate::list_surfaces::search::build_exact_total_search_envelope(
                result_values.len(),
                *total,
            )
        }
        _ => fallback_search_envelope(
            result_values.len(),
            interval_has_more,
            result.engine_capped,
            false,
        ),
    } {
        crate::list_surfaces::search::attach_projected_search_envelope(&mut extras, &envelope);
    }
    let response = search_response(
        req,
        SearchResponseParts {
            query,
            interpreted_as,
            query_kind: query_kind_label(shape.kind),
            semantic_status,
            status: if building_fallback || !result.index_read_gaps.is_empty() {
                "partial"
            } else {
                "ready"
            },
            complete: !building_fallback
                && !(explicit_pattern
                    && (result.engine_capped || bounded_walk || result.skipped_foreign_mounts > 0))
                && result.index_read_gaps.is_empty(),
            text,
            results: result_values,
            more_available: interval_has_more,
            engine_capped: result.engine_capped,
            fully_degraded: result.fully_degraded,
            warnings,
            extras,
        },
    );
    if let Some(page) = pattern_page {
        *page = Some(ChildPatternPage::Regex(regex_route::ChildPage {
            summary: result,
            ranked: ranked_page,
            candidate_files,
        }));
    }
    response
}

/// Run the regex or literal route over the ready trigram index and rank the
/// files it finds (see [`regex_route`]).
///
/// Returns the ranked result and, when a bound stopped the examination before
/// every candidate file was read, a line saying how much was covered. Returns
/// `None` when no ready index snapshot can be read within the interactive
/// budget; the caller then runs the bounded grep scan instead.
fn ranked_regex_route_result(
    ctx: &AppContext,
    project_root: &Path,
    compiled: &pattern_compile::CompiledPattern,
    include_tests: bool,
    query: &str,
) -> Option<std::io::Result<(regex_route::RankedFiles, Option<String>)>> {
    let collection = regex_route_collection(ctx, compiled, include_tests)?;
    Some(collection.map(|collection| rank_regex_collection(collection, project_root, query)))
}

fn rank_regex_collection(
    collection: crate::search_index::GrepFileCollection,
    project_root: &Path,
    query: &str,
) -> (regex_route::RankedFiles, Option<String>) {
    let note = collection.examination_capped.then(|| {
        regex_route::examination_disclosure(collection.files_examined, collection.candidate_files)
    });
    (
        regex_route::rank_collection(
            collection,
            project_root,
            query,
            regex_route::RecencyTiebreak::NewestFirst,
        ),
        note,
    )
}

#[cfg(test)]
thread_local! {
    static REGEX_ROUTE_LOCK_HOOK: std::cell::RefCell<Option<Box<dyn FnMut(bool)>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn regex_route_lock_hook(timed_out: bool) {
    REGEX_ROUTE_LOCK_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook(timed_out);
        }
    });
}

/// Every file the ready trigram index admits for `compiled`, verified within
/// the regex route's bounds. `None` when no ready index snapshot can be read
/// within the interactive budget.
fn regex_route_collection(
    ctx: &AppContext,
    compiled: &pattern_compile::CompiledPattern,
    include_tests: bool,
) -> Option<std::io::Result<crate::search_index::GrepFileCollection>> {
    let snapshot = {
        #[cfg(test)]
        regex_route_lock_hook(false);
        // The checkout's text index names the candidate files, when ready.
        match waits::timed(waits::SearchWait::TextSearch, || {
            data_layer_regex_candidates(ctx, compiled)
        })? {
            Ok(snapshot) => snapshot,
            Err(error) => return Some(Err(error)),
        }
    };
    let scope = crate::search_index::resolve_search_scope(&grep_executor::project_root(ctx), None);
    if !scope.use_index {
        return None;
    }
    // Candidate files are verified on the global Rayon pool; the searching
    // thread waits for that whole parallel section.
    let collection = waits::timed(waits::SearchWait::Rayon, || {
        snapshot.collect_grep_matches_by_file(
            compiled,
            &folder_scope::filters(),
            &scope.root,
            grep_path_exclusion(include_tests),
            regex_route::limits(),
            &regex_route::examine_priority,
            &regex_route::keep_past_line_limit,
        )
    });
    Some(collection)
}

/// The files the data layer's text index (its checkout's text plane) admits
/// for `compiled`, as a snapshot the regex route verifies: `None` when this
/// root's checkout has no ready text index.
fn data_layer_regex_candidates(
    ctx: &AppContext,
    compiled: &pattern_compile::CompiledPattern,
) -> Option<std::io::Result<crate::search_index::SearchIndexSnapshot>> {
    let view = crate::data_layer::text_scope::ready_view(ctx)?;
    let folder = folder_scope::folder();
    let scope = crate::data_layer::text_scope::ViewScope::of(
        view,
        folder
            .as_deref()
            .unwrap_or(&grep_executor::project_root(ctx)),
    )?;
    Some(
        scope
            .candidates(compiled)
            .map_err(|error| std::io::Error::other(error.to_string())),
    )
}

fn short_regex_compile_reason(message: &str) -> Cow<'_, str> {
    let trimmed = message.trim();
    let reason = trimmed
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.chars().all(|ch| ch == '^'))
        .unwrap_or(trimmed);
    Cow::Borrowed(
        reason
            .strip_prefix("error: ")
            .or_else(|| reason.strip_prefix("invalid regex: "))
            .unwrap_or(reason),
    )
}

fn auto_regex_literal_fallback_warning(reason: impl AsRef<str>) -> String {
    format!(
        "Query looked like a regex but failed to compile ({}); searched literally instead. Use grep when explicit regex lane control is required.",
        reason.as_ref()
    )
}

#[derive(Clone)]
struct PreparedEngineLane {
    kind: SearchLaneKind,
    candidates: Vec<CandidateResult>,
}

impl SearchLane for PreparedEngineLane {
    fn kind(&self) -> SearchLaneKind {
        self.kind
    }

    fn execute(&self, _input: &LaneInput<'_>) -> std::io::Result<LaneExecution> {
        Ok(LaneExecution {
            kind: self.kind,
            candidates: self.candidates.clone(),
        })
    }
}

struct EngineRanking {
    results: Vec<HybridResult>,
    excluded_test_name_match: bool,
    more_available: bool,
    engine_capped: bool,
    results_list_envelope: ListEnvelope,
    confidence_line: Option<&'static str>,
    structured_content: serde_json::Value,
    /// Present only when the benchmark-only recall audit is switched on in the
    /// process environment; see `recall_audit`.
    recall_audit: Option<serde_json::Value>,
    /// Page entries dropped because their file is not on disk (stale index).
    missing_on_disk: usize,
    anchored_admission: (usize, usize),
    exact_disclosures: Vec<String>,
    index_disclosures: Vec<String>,
    /// Files the exact pass matched, before paging. A reply's notices use it to
    /// say what the exact pass found instead of assuming it found something.
    exact_match_files: usize,
    /// One short line when a configured reranker was skipped (for example on
    /// a timeout) and the fused order was kept.
    rerank_note: Option<String>,
    /// Split requests only: every file the query's lanes carried, for the
    /// pattern summary line and each result's `matched_by`.
    prose_found: Option<HashSet<PathBuf>>,
    /// Split requests only: the first block's placements, in order, with the
    /// bonuses that placed each entry.
    split_placements: Option<Vec<split_query::Placement>>,
    /// Set when an identifier query names something that occurs nowhere in
    /// the index. Its nearest names are then the results, and its rendering
    /// replaces the rendered result list.
    not_found: Option<nearest_names::NotFoundAnswer>,
    /// Set when a code-literal query occurs in no indexed file: the literal
    /// as the reply names it. The results are then only similar, and are
    /// rendered as such.
    literal_absent: Option<String>,
}

/// `source` of a result that is a nearest name in a not-found answer.
const NEAREST_NAME_SOURCE: &str = "nearest_name";

/// Results whose snippet the engine already chose (a matching line or a
/// nearest name's line) rather than one read from the symbol range.
fn snippet_set_by_engine(result: &HybridResult) -> bool {
    (result.source == "lexical" && matches!(result.kind, SymbolKind::FileSummary))
        || result.source == NEAREST_NAME_SOURCE
}

/// Most files the presence check reads for one query before it gives up.
const LITERAL_PRESENCE_MAX_READS: usize = 256;

/// How long the presence check may read files for one query before it
/// gives up.
const LITERAL_PRESENCE_BUDGET: Duration = Duration::from_millis(250);

#[cfg(test)]
thread_local! {
    /// Files the presence check read on this thread.
    static LITERAL_PRESENCE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Times the presence check went past the exact candidates to the
    /// corpus on this thread.
    static LITERAL_PRESENCE_CORPUS_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Replaces `LITERAL_PRESENCE_MAX_READS` on this thread.
    static LITERAL_PRESENCE_MAX_READS_OVERRIDE: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

/// The presence check's counters on this thread, as (files read, corpus
/// scans), reset to zero.
#[cfg(test)]
fn take_literal_presence_counts() -> (usize, usize) {
    (
        LITERAL_PRESENCE_READS.with(|count| count.replace(0)),
        LITERAL_PRESENCE_CORPUS_SCANS.with(|count| count.replace(0)),
    )
}

fn literal_presence_max_reads() -> usize {
    #[cfg(test)]
    if let Some(limit) = LITERAL_PRESENCE_MAX_READS_OVERRIDE.with(std::cell::Cell::get) {
        return limit;
    }
    LITERAL_PRESENCE_MAX_READS
}

fn file_stamp(path: &Path) -> memo::FileStamp {
    fs::metadata(path)
        .ok()
        .map(|metadata| (metadata.len(), metadata.modified().ok()))
}

/// Whether some file holds the whole of `phrase`, for the missing-literal
/// notice; only `Absent` lets the reply say no file contains it.
///
/// The answer is settled once per query (root, index generation, literal)
/// and kept in the exact memo, so later pages of the same query reuse it:
/// they only check, from file metadata and the index's postings, that the
/// files it rests on are unchanged and that no new file may hold the
/// literal.
fn literal_presence(
    ctx: &AppContext,
    index: crate::commands::data_search::TextIndex<'_>,
    project_root: &Path,
    generation: &GenerationToken,
    phrase: &str,
    exact_candidates: &[CandidateResult],
) -> std::io::Result<memo::LiteralPresence> {
    let normalized = exact_lane::normalize_exact_phrase(phrase);
    let key = (
        project_root.to_path_buf(),
        folder_scope::memo_generation(generation.clone()),
        normalized.clone(),
    );
    let store = ctx.search_exact_memo();
    if let Some(entry) = store.literal_presence(&key) {
        if literal_presence_still_holds(&entry, index, phrase, project_root)? {
            return Ok(entry.presence);
        }
    }
    let entry = match settle_literal_presence(
        index,
        project_root,
        phrase,
        &normalized,
        exact_candidates,
    )? {
        Settled::Entry(entry) => entry,
        // A cancelled request makes no claim, and its answer is not kept:
        // a later request has to settle it again.
        Settled::Cancelled => return Ok(memo::LiteralPresence::Undetermined),
    };
    let presence = entry.presence;
    // Nothing a cancelled request settled is kept, however its checks ended:
    // a read the cancellation cut short can look like a binary or unreadable
    // file, and a kept `Undetermined` would then stand for every later page.
    // Checked here, at the one place an answer is kept, so it covers every
    // way the checks can end. The cancelled request makes no claim.
    if crate::executor::current_job_cancelled() {
        return Ok(memo::LiteralPresence::Undetermined);
    }
    store.store_literal_presence(key, entry);
    Ok(presence)
}

/// Whether a kept answer still describes the files: the files it read are
/// the same size and age, and for an absence the index offers the same
/// possible holders (a file that gained the literal would join them).
fn literal_presence_still_holds(
    entry: &memo::LiteralPresenceEntry,
    index: crate::commands::data_search::TextIndex<'_>,
    phrase: &str,
    project_root: &Path,
) -> std::io::Result<bool> {
    let unchanged = entry
        .read
        .iter()
        .all(|(path, stamp)| stamp.is_some() && file_stamp(path) == *stamp);
    Ok(match entry.presence {
        // Making no claim is always safe, and repeating the same bounded
        // check on every page would cost each page what the first one did.
        memo::LiteralPresence::Undetermined => true,
        memo::LiteralPresence::Present => unchanged,
        memo::LiteralPresence::Absent => {
            unchanged
                && index
                    .files_possibly_holding_phrase(phrase, project_root)?
                    .map(|mut files| {
                        let in_folder = folder_scope::predicate();
                        files.retain(|path| in_folder(path));
                        files
                    })
                    .as_ref()
                    == Some(&entry.candidates)
        }
    })
}

/// Files read by one presence check, within its bounds.
struct PresenceReads {
    normalized: String,
    deadline: Instant,
    max_reads: usize,
    read: Vec<(PathBuf, memo::FileStamp)>,
    seen: HashSet<PathBuf>,
}

impl PresenceReads {
    /// `Ok(Some(true))` when `path` holds the literal, `Ok(Some(false))` when
    /// it does not (or was already read), `Ok(None)` when the check cannot
    /// tell: its bounds ran out or the file could not be read. `Err` when
    /// the request was cancelled.
    fn holds(&mut self, path: &Path) -> Result<Option<bool>, PresenceCancelled> {
        if !self.seen.insert(path.to_path_buf()) {
            return Ok(Some(false));
        }
        if self.read.len() >= self.max_reads || Instant::now() >= self.deadline {
            return Ok(None);
        }
        #[cfg(test)]
        LITERAL_PRESENCE_READS.with(|count| count.set(count.get() + 1));
        match presence_check(path, &self.normalized, self.deadline) {
            PresenceCheck::Read(stamp, holds) => {
                self.read.push((path.to_path_buf(), stamp));
                Ok(Some(holds))
            }
            PresenceCheck::Unknown => Ok(None),
            PresenceCheck::Cancelled => Err(PresenceCancelled),
        }
    }

    fn entry(
        self,
        presence: memo::LiteralPresence,
        candidates: Vec<PathBuf>,
    ) -> memo::LiteralPresenceEntry {
        let read = match presence {
            // A presence rests on its holder alone, the last file read.
            memo::LiteralPresence::Present => self.read.into_iter().last().into_iter().collect(),
            memo::LiteralPresence::Absent => self.read,
            memo::LiteralPresence::Undetermined => Vec::new(),
        };
        memo::LiteralPresenceEntry {
            presence,
            read,
            candidates,
        }
    }
}

/// The request was cancelled during a presence check.
struct PresenceCancelled;

/// What one file's presence check found.
enum PresenceCheck {
    /// The file's stamp from before its bytes were read, and whether its
    /// text holds the literal.
    Read(memo::FileStamp, bool),
    /// The file cannot be read, is binary or not UTF-8, or its check ran out
    /// of time.
    Unknown,
    /// The request was cancelled while the file was read.
    Cancelled,
}

/// How a presence check settled.
enum Settled {
    Entry(memo::LiteralPresenceEntry),
    /// The request was cancelled; nothing was settled, and nothing may be
    /// kept in the memo.
    Cancelled,
}

/// Whether `path`'s text holds `normalized`, with the file's stamp from
/// before its bytes were read; `Unknown` when the file cannot be read or is
/// binary or not UTF-8 (as `read_searchable_text`).
///
/// The request's set serves bytes an earlier phase read only when that
/// phase stamped them first. Bytes kept without a stamp are read again: a
/// stamp taken now could be newer than those bytes, and the memo would then
/// keep an answer about older text as if it described the current file.
///
/// A large file is read in steps (see [`crate::large_read`]) and not kept
/// for later phases; `deadline` and the request's cancellation are checked
/// before each step.
fn presence_check(path: &Path, normalized: &str, deadline: Instant) -> PresenceCheck {
    presence_check_after_unstamped_stat(path, normalized, deadline, || {})
}

fn presence_check_after_unstamped_stat(
    path: &Path,
    normalized: &str,
    deadline: Instant,
    after_stat: impl FnOnce(),
) -> PresenceCheck {
    #[cfg(test)]
    PRESENCE_CHECK_STARTED.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook();
        }
    });
    let files = request_files::current();
    let kept = files.as_ref().and_then(|files| files.kept(path));
    let file = match kept {
        Some(file) if file.stat().is_some() => file,
        Some(_) => {
            #[cfg(test)]
            test_bridge::record_request_file_read(path);
            let stamp = file_stamp(path);
            after_stat();
            // Reopen unstamped source through the streaming reader even when
            // the earlier path stat was small: the file may have grown since.
            return stream_presence_check(path, stamp, normalized, deadline);
        }
        None => {
            // A large file is read in steps instead, outside the request's
            // file set, which never keeps it. The set's budget is 32 MiB, so
            // a file of 4 to 32 MiB that a whole read would have left there
            // is now read again by any later phase that wants it.
            let mut large = None;
            let fetched = request_files::read_through(files.as_deref(), path, |path| {
                let stat = fs::metadata(path)
                    .ok()
                    .map(|metadata| request_files::FileStat::of(&metadata));
                if let Some(stat) = stat.filter(|stat| crate::large_read::is_large(stat.size)) {
                    large = Some(stat);
                    return Err(std::io::Error::other("read in steps"));
                }
                let mut reader = crate::bounded_io::reader(path, None)?;
                if crate::large_read::is_large(reader.size_at_open()) {
                    large = Some(stat.unwrap_or(request_files::FileStat {
                        size: reader.size_at_open(),
                        modified: None,
                        file_id: None,
                    }));
                    return Err(std::io::Error::other("read in steps"));
                }
                Ok((
                    reader.append(Vec::new(), reader.size_at_open() as usize)?,
                    stat,
                ))
            });
            if let Some(stat) = large {
                return stream_presence_check(
                    path,
                    Some((stat.size, stat.modified)),
                    normalized,
                    deadline,
                );
            }
            let Ok(fetched) = fetched else {
                return PresenceCheck::Unknown;
            };
            if fetched.fresh {
                crate::large_read::record_whole(
                    crate::large_read::Site::Presence,
                    fetched.file.bytes().len(),
                );
            }
            fetched.file
        }
    };
    let stamp = file.stat().map(|stat| (stat.size, stat.modified));
    if crate::search_index::is_binary_bytes(file.bytes()) {
        return PresenceCheck::Unknown;
    }
    let Some(text) = file.utf8() else {
        return PresenceCheck::Unknown;
    };
    PresenceCheck::Read(
        stamp,
        exact_lane::normalize_exact_phrase(text).contains(normalized),
    )
}

/// [`presence_check`] for a large file: opened as `bounded_io::read` opens
/// it, then read in steps up to its size at open. The phase deadline is not
/// handed to the reader, whose own deadline would mark the request's I/O
/// budget as failed; it is checked here before each step instead.
fn stream_presence_check(
    path: &Path,
    stamp: memo::FileStamp,
    normalized: &str,
    deadline: Instant,
) -> PresenceCheck {
    let Ok(mut reader) = crate::bounded_io::reader(path, None) else {
        return PresenceCheck::Unknown;
    };
    let size = reader.size_at_open();
    let token = crate::executor::current_job_cancellation();
    let (read, bytes) =
        crate::large_read::stream_presence(&mut reader, size, normalized.as_bytes(), || {
            #[cfg(test)]
            if PRESENCE_CANCELLED_FOR_TEST.with(std::cell::Cell::get) {
                return Some(crate::large_read::Interrupted::Cancelled);
            }
            if token
                .as_ref()
                .is_some_and(|token| token.cancel_requested_before_commit())
            {
                return Some(crate::large_read::Interrupted::Cancelled);
            }
            (presence_test_now() >= deadline).then_some(crate::large_read::Interrupted::Deadline)
        });
    crate::large_read::record(crate::large_read::Site::Presence, size, bytes);
    match read {
        crate::large_read::PresenceRead::Holds(holds) => PresenceCheck::Read(stamp, holds),
        crate::large_read::PresenceRead::Unreadable
        | crate::large_read::PresenceRead::Interrupted(crate::large_read::Interrupted::Deadline) => {
            PresenceCheck::Unknown
        }
        crate::large_read::PresenceRead::Interrupted(crate::large_read::Interrupted::Cancelled) => {
            PresenceCheck::Cancelled
        }
    }
}

/// The presence check's clock, which tests can move forward.
fn presence_test_now() -> Instant {
    #[cfg(test)]
    if let Some(advance) = PRESENCE_CLOCK_ADVANCE.with(std::cell::Cell::get) {
        return Instant::now() + advance;
    }
    Instant::now()
}

#[cfg(test)]
thread_local! {
    /// Moves the streamed presence check's clock forward on this thread.
    static PRESENCE_CLOCK_ADVANCE: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
    /// Makes the streamed presence check see its request as cancelled.
    static PRESENCE_CANCELLED_FOR_TEST: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    /// Runs as each file's presence check starts on this thread.
    static PRESENCE_CHECK_STARTED: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Settle whether some file holds the literal, reading as little as
/// possible: the exact candidates first, in rank order, stopping at the first
/// that holds it (the common case reads one file); only when none does, the
/// other files the index says may hold it, again stopping at the first
/// holder. Running out of reads or time, or meeting an unreadable file,
/// settles nothing: that is never an absence.
fn settle_literal_presence(
    index: crate::commands::data_search::TextIndex<'_>,
    project_root: &Path,
    phrase: &str,
    normalized: &str,
    exact_candidates: &[CandidateResult],
) -> std::io::Result<Settled> {
    use memo::LiteralPresence::{Absent, Present, Undetermined};
    let mut reads = PresenceReads {
        normalized: normalized.to_string(),
        deadline: Instant::now() + LITERAL_PRESENCE_BUDGET,
        max_reads: literal_presence_max_reads(),
        read: Vec::new(),
        seen: HashSet::new(),
    };
    for candidate in exact_candidates {
        match reads.holds(&candidate.path) {
            Ok(Some(true)) => return Ok(Settled::Entry(reads.entry(Present, Vec::new()))),
            Ok(Some(false)) => {}
            Ok(None) => return Ok(Settled::Entry(reads.entry(Undetermined, Vec::new()))),
            Err(PresenceCancelled) => return Ok(Settled::Cancelled),
        }
    }
    #[cfg(test)]
    LITERAL_PRESENCE_CORPUS_SCANS.with(|count| count.set(count.get() + 1));
    let Some(mut candidates) = index.files_possibly_holding_phrase(phrase, project_root)? else {
        return Ok(Settled::Entry(reads.entry(Undetermined, Vec::new())));
    };
    let in_folder = folder_scope::predicate();
    candidates.retain(|path| in_folder(path));
    for path in &candidates {
        match reads.holds(path) {
            Ok(Some(true)) => return Ok(Settled::Entry(reads.entry(Present, Vec::new()))),
            Ok(Some(false)) => {}
            Ok(None) => return Ok(Settled::Entry(reads.entry(Undetermined, Vec::new()))),
            Err(PresenceCancelled) => return Ok(Settled::Cancelled),
        }
    }
    Ok(Settled::Entry(reads.entry(Absent, candidates)))
}

/// What a request carrying both `query` and `pattern` adds to an engine run.
struct SplitEngineInput<'a> {
    patterns: &'a split_query::PatternList,
    identity: split_query::SplitListIdentity,
    /// Each selective definition file's best semantic cosine with the query,
    /// and the query's best cosine, for admission (see
    /// `split_query::has_query_relevance`).
    definition_cosines: HashMap<PathBuf, f32>,
    top_cosine: Option<f32>,
}

/// Append the reranker's skip note, if any, to the response text.
fn disclose_rerank_note(note: &Option<String>, text: &mut String) {
    if let Some(note) = note {
        text.push_str(&format!("\n\n({note})"));
    }
}

/// Report page entries that were dropped because their file is not on disk,
/// in the JSON extras and as a note appended to the text.
fn disclose_missing_on_disk(
    missing_on_disk: usize,
    text: &mut String,
    extras: &mut serde_json::Map<String, serde_json::Value>,
) {
    if missing_on_disk == 0 {
        return;
    }
    extras.insert(
        "missing_on_disk_dropped".to_string(),
        serde_json::json!(missing_on_disk),
    );
    text.push_str(&format!(
        "\n\n({missing_on_disk} indexed path(s) no longer on disk in this checkout were left out of this page; the index is out of date.)"
    ));
}

fn disclose_exact_gaps(
    disclosures: &[String],
    text: &mut String,
    extras: &mut serde_json::Map<String, serde_json::Value>,
) {
    if disclosures.is_empty() {
        return;
    }
    extras.insert("complete".into(), serde_json::json!(false));
    extras.insert("exact_fallback_gap".into(), serde_json::json!(disclosures));
    for disclosure in disclosures {
        text.push('\n');
        text.push_str(disclosure);
    }
}

fn disclose_index_gaps(
    disclosures: &[String],
    text: &mut String,
    extras: &mut serde_json::Map<String, serde_json::Value>,
) {
    if disclosures.is_empty() {
        return;
    }
    extras.insert("complete".into(), serde_json::json!(false));
    extras.insert("index_read_gap".into(), serde_json::json!(disclosures));
    for reason in disclosures {
        text.push('\n');
        text.push_str(reason);
    }
}

fn disclose_anchored_admission(
    (examined, excluded): (usize, usize),
    text: &mut String,
    extras: &mut serde_json::Map<String, serde_json::Value>,
) {
    if excluded == 0 {
        return;
    }
    extras.insert("complete".into(), serde_json::json!(false));
    extras.insert(
        "anchored_admission_gap".into(),
        serde_json::json!({
            "candidates_examined": examined,
            "files_excluded": excluded,
            "reason": "exact corpus admission: at most 1048576 bytes, readable UTF-8 text"
        }),
    );
    text.push_str(&format!("\nAnchored verification cut short: {excluded} of {examined} candidate files excluded by exact corpus admission (readable UTF-8 text, at most 1048576 bytes). Narrow to smaller text files or read a specific file range.\nshown {} of {examined} candidate files verified (corpus admission gap) · narrow: path, file range", examined - excluded));
}

/// The line of `file` that best shows why it matched `query`, as a 0-based
/// line number and display text. The text is bounded by `snippet_bounds`: a
/// long line (minified code, a single-line JSON document) yields a window
/// around the match, never the whole line.
/// This best-effort Option form is only for presentation. Callers that feed a
/// cross-request memo must use the checked form so failed reads stay distinct.
fn matching_line_from_source(
    file: &Path,
    query: &str,
    symbol_range: Option<SymbolOffsetRange>,
) -> Option<(u32, String)> {
    matching_line_from_source_checked(file, query, symbol_range)
        .ok()
        .flatten()
}

/// Keep source-reading errors separate from a successful read with no matching line.
fn matching_line_from_source_checked(
    file: &Path,
    query: &str,
    symbol_range: Option<SymbolOffsetRange>,
) -> std::io::Result<Option<(u32, String)>> {
    if request_files::current()
        .and_then(|files| files.kept(file))
        .is_none()
        && fs::metadata(file).is_ok_and(|metadata| crate::large_read::is_large(metadata.len()))
    {
        let find = || matching_line_streamed(file, query, symbol_range);
        return match request_files::current() {
            Some(files) => files.matching_line_checked(
                file,
                query,
                symbol_range.map(|range| (range.start, range.end)),
                find,
            ),
            None => find(),
        };
    }
    let Some(files) = request_files::current() else {
        let read_cost = telemetry::CostPhase::start("matching_read");
        let source = waits::timed(waits::SearchWait::FileRead, || {
            request_files::read_through(None, file, |path| {
                crate::large_read::counted(
                    crate::large_read::Site::MatchingLine,
                    read_whole_source_file(path),
                )
            })
        })?;
        drop(read_cost);
        return Ok(source
            .file
            .utf8()
            .and_then(|source| matching_line_in_text(source, query, symbol_range)));
    };
    // The reranker's candidate text asks for the same line of the same file;
    // the request's set answers both from one search of the text.
    files.matching_line_checked(
        file,
        query,
        symbol_range.map(|range| (range.start, range.end)),
        || {
            let read_cost = telemetry::CostPhase::start("matching_read");
            let fetched = waits::timed(waits::SearchWait::FileRead, || {
                files.read(file, |path| {
                    crate::large_read::counted(
                        crate::large_read::Site::MatchingLine,
                        read_whole_source_file(path),
                    )
                })
            })?;
            drop(read_cost);
            Ok(fetched
                .file
                .utf8()
                .and_then(|source| matching_line_in_text(source, query, symbol_range)))
        },
    )
}

fn matching_line_streamed(
    file: &Path,
    query: &str,
    symbol_range: Option<SymbolOffsetRange>,
) -> std::io::Result<Option<(u32, String)>> {
    let phrase = exact_lane::normalize_exact_phrase(exact_lane::exact_phrase(query));
    let content_tokens = query_shape::extract_content_tokens(query);
    let tokens = content_tokens
        .iter()
        .map(|token| {
            token
                .chars()
                .filter(|ch| ch.is_alphanumeric())
                .flat_map(char::to_lowercase)
                .collect::<String>()
        })
        .filter(|token| token.len() >= 3)
        .collect::<Vec<_>>();
    let mut valid = true;
    let mut phrase_line = None;
    let mut best = None;
    let mut best_score = 0usize;
    let mut fallback = None;
    crate::large_read::visit_lines(
        file,
        crate::large_read::Site::MatchingLine,
        |index, offset, bytes| {
            let Ok(source) = std::str::from_utf8(bytes) else {
                valid = false;
                return;
            };
            if let Some(range) = symbol_range {
                if range.start >= offset
                    && (range.start < offset + bytes.len() || !bytes.ends_with(b"\n"))
                {
                    fallback = line_at_offset(source, range.start.saturating_sub(offset))
                        .map(|(_, text)| (index as u32, text));
                }
            }
            if phrase_line.is_some() {
                return;
            }
            if !phrase.is_empty() {
                if let Some((_, line)) = matching_phrase_line(source, &phrase) {
                    let anchor = phrase
                        .split(' ')
                        .next()
                        .and_then(|word| snippet_bounds::find_ascii_case_insensitive(line, word))
                        .unwrap_or(0);
                    phrase_line = Some((
                        index as u32,
                        snippet_bounds::window_snippet_line(line, anchor),
                    ));
                    return;
                }
            }
            if let Some((score, _, line)) = MatchingSource::new(source).best_line(source, &tokens) {
                if score > best_score {
                    best_score = score;
                    let anchor = content_tokens
                        .iter()
                        .filter_map(|token| {
                            snippet_bounds::find_ascii_case_insensitive(
                                line,
                                &token.to_ascii_lowercase(),
                            )
                        })
                        .min()
                        .unwrap_or(0);
                    best = Some((
                        index as u32,
                        snippet_bounds::window_snippet_line(line, anchor),
                    ));
                }
            }
        },
    )?;
    Ok(valid.then(|| phrase_line.or(best).or(fallback)).flatten())
}

/// Preparation is addressed by the bytes just read, not a path or watcher
/// generation: edits are visible immediately, even before index refresh.
fn matching_line_in_text(
    source: &str,
    query: &str,
    symbol_range: Option<SymbolOffsetRange>,
) -> Option<(u32, String)> {
    let _cost = telemetry::CostPhase::start("matching_line");
    telemetry::cost_count("matching_calls", 1);
    let phrase_cost = telemetry::CostPhase::start("matching_phrase");
    let phrase_wait = waits::time(waits::SearchWait::MatchingPhrase);
    let normalized_phrase = exact_lane::normalize_exact_phrase(exact_lane::exact_phrase(query));
    if !normalized_phrase.is_empty() {
        if let Some((line_index, line)) = matching_phrase_line(source, &normalized_phrase) {
            // The phrase matched after whitespace normalization, so its first
            // word locates the match in the raw line.
            let anchor = normalized_phrase
                .split(' ')
                .next()
                .and_then(|word| snippet_bounds::find_ascii_case_insensitive(line, word))
                .unwrap_or(0);
            return Some((
                u32::try_from(line_index).ok()?,
                snippet_bounds::window_snippet_line(line, anchor),
            ));
        }
    }

    drop(phrase_cost);
    drop(phrase_wait);
    let content_tokens = query_shape::extract_content_tokens(query);
    let compact_tokens = content_tokens
        .iter()
        .map(|token| {
            token
                .chars()
                .filter(|character| character.is_alphanumeric())
                .flat_map(char::to_lowercase)
                .collect::<String>()
        })
        .filter(|token| token.len() >= 3)
        .collect::<Vec<_>>();
    if compact_tokens.is_empty() {
        return line_at_offset(source, symbol_range?.start);
    }
    let prepare_cost = telemetry::CostPhase::start("matching_prepare");
    let prepare_wait = waits::time(waits::SearchWait::MatchingPrepare);
    let prepared = matching_source_cache::shared().prepare(source);
    drop(prepare_cost);
    drop(prepare_wait);
    let best_cost = telemetry::CostPhase::start("matching_best_line");
    let best_wait = waits::time(waits::SearchWait::MatchingBestLine);
    let best = prepared.best_line(source, &compact_tokens);
    drop(best_cost);
    drop(best_wait);
    if let Some((_, line_index, line)) = best {
        // Start the shown part of a long line at the earliest query token it
        // contains, so the window covers the region that made the line match.
        let anchor = content_tokens
            .iter()
            .filter_map(|token| {
                snippet_bounds::find_ascii_case_insensitive(line, &token.to_ascii_lowercase())
            })
            .min()
            .unwrap_or(0);
        return Some((
            u32::try_from(line_index).ok()?,
            snippet_bounds::window_snippet_line(line, anchor),
        ));
    }

    line_at_offset(source, symbol_range?.start)
}

fn matching_phrase_line<'a>(source: &'a str, phrase: &str) -> Option<(usize, &'a str)> {
    let word = phrase.split(' ').next()?;
    let first = *word.as_bytes().first()?;
    let bytes = source.as_bytes();
    let mut after_line = 0;
    let mut line_index = 0;
    let mut normalized = String::new();
    // Whitespace folding cannot create a word. Find its raw bytes first and
    // normalize only lines containing it; ASCII case folding preserves offsets
    // and leaves non-ASCII bytes unchanged, just like phrase normalization.
    for start in memchr::memchr2_iter(first, first.to_ascii_uppercase(), bytes) {
        if start < after_line
            || !bytes[start..]
                .get(..word.len())
                .is_some_and(|candidate| candidate.eq_ignore_ascii_case(word.as_bytes()))
        {
            continue;
        }
        let preceding = &bytes[after_line..start];
        line_index += memchr::memchr_iter(b'\n', preceding).count();
        let line_start = memchr::memrchr(b'\n', preceding)
            .map_or(after_line, |newline| after_line + newline + 1);
        let line_end =
            memchr::memchr(b'\n', &bytes[start..]).map_or(bytes.len(), |newline| start + newline);
        let raw = &source[line_start..line_end];
        let line = if line_end < bytes.len() {
            raw.strip_suffix('\r').unwrap_or(raw)
        } else {
            raw
        };
        telemetry::cost_count("matching_phrase_lines_prepared", 1);
        #[cfg(test)]
        MATCHING_PHRASE_LINES_PREPARED.with(|count| count.set(count.get() + 1));
        normalized.clear();
        exact_lane::push_normalized_exact_phrase(line, &mut normalized);
        if normalized.contains(phrase) {
            return Some((line_index, line));
        }
        after_line = line_end.saturating_add(1);
        line_index += 1;
    }
    None
}

struct MatchingContentLine {
    compact: std::ops::Range<usize>,
    trigrams: std::sync::OnceLock<Box<[[u8; 3]]>>,
}

struct MatchingSource {
    lines: Vec<MatchingContentLine>,
    compact: String,
}

impl MatchingSource {
    fn new(source: &str) -> Self {
        let _cost = telemetry::CostPhase::start("matching_source_new");
        // The fuzzy scorer needs compact text only after the phrase scan misses.
        // Pack it in one buffer, keeping line boundaries so trigrams cannot
        // cross a newline. Phrase normalization needs no retained per-line text.
        let mut compact = String::new();
        let lines = source
            .lines()
            .map(|line| {
                telemetry::cost_count("matching_lines_prepared", 1);
                let compact_start = compact.len();
                if line.is_ascii() {
                    compact.extend(
                        line.bytes()
                            .filter(u8::is_ascii_alphanumeric)
                            .map(|byte| byte.to_ascii_lowercase() as char),
                    );
                } else {
                    compact.extend(
                        line.chars()
                            .filter(|ch| ch.is_alphanumeric())
                            .flat_map(char::to_lowercase),
                    );
                }
                MatchingContentLine {
                    compact: compact_start..compact.len(),
                    trigrams: std::sync::OnceLock::new(),
                }
            })
            .collect();
        compact.shrink_to_fit();
        Self { lines, compact }
    }

    // Reserve the worst-case trigram storage before lazy initialization, so
    // concurrent queries cannot grow a retained entry beyond its cache charge.
    fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.lines.capacity() * std::mem::size_of::<MatchingContentLine>()
            + self.compact.capacity()
            + self
                .lines
                .iter()
                .map(|line| line.compact.len().saturating_sub(2) * 3)
                .sum::<usize>()
    }

    fn best_line<'a>(&self, source: &'a str, tokens: &[String]) -> Option<(usize, usize, &'a str)> {
        if tokens.is_empty() {
            return None;
        }
        let perfect_score = tokens
            .iter()
            .map(|token| token.len().saturating_mul(4))
            .sum::<usize>();
        let mut best = None;
        let mut best_score = 0_usize;
        let mut missing = Vec::with_capacity(tokens.len());
        for (index, (line, prepared)) in source.lines().zip(&self.lines).enumerate() {
            telemetry::cost_count("matching_best_lines_used", 1);
            let compact = &self.compact[prepared.compact.clone()];
            missing.clear();
            let mut score = 0_usize;
            let mut remaining = 0_usize;
            for token in tokens {
                if compact.contains(token) {
                    score += token.len().saturating_mul(4);
                } else {
                    missing.push(token);
                    remaining += token.len().saturating_sub(2);
                }
            }
            // A missing token contributes at most one point per byte trigram,
            // including repeats. Equal scores keep the earlier source line.
            if score.saturating_add(remaining) <= best_score {
                continue;
            }
            if !missing.is_empty() {
                let mut other_wait = prepared
                    .trigrams
                    .get()
                    .is_none()
                    .then(|| waits::time(waits::SearchWait::MatchingTrigramWait));
                let trigrams = prepared.trigrams.get_or_init(|| {
                    other_wait = None;
                    let _build = waits::time(waits::SearchWait::MatchingTrigrams);
                    let mut trigrams = compact
                        .as_bytes()
                        .windows(3)
                        .map(|trigram| {
                            #[cfg(test)]
                            MATCHING_LINE_TRIGRAM_VISITS.with(|count| count.set(count.get() + 1));
                            [trigram[0], trigram[1], trigram[2]]
                        })
                        .collect::<Vec<_>>();
                    trigrams.sort_unstable();
                    trigrams.dedup();
                    trigrams.into_boxed_slice()
                });
                drop(other_wait);
                for token in &missing {
                    remaining -= token.len().saturating_sub(2);
                    score += token
                        .as_bytes()
                        .windows(3)
                        .filter(|trigram| {
                            trigrams
                                .binary_search(&[trigram[0], trigram[1], trigram[2]])
                                .is_ok()
                        })
                        .count();
                    if score.saturating_add(remaining) <= best_score {
                        break;
                    }
                }
            }
            if score > best_score {
                best_score = score;
                best = Some((score, index, line));
                if score == perfect_score {
                    break;
                }
            }
        }
        best
    }
}

#[cfg(test)]
fn best_content_line<'a>(
    source: &'a str,
    compact_tokens: &[String],
) -> Option<(usize, usize, &'a str)> {
    MatchingSource::new(source).best_line(source, compact_tokens)
}

#[cfg(test)]
thread_local! {
    static MATCHING_LINE_TRIGRAM_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static MATCHING_PHRASE_LINES_PREPARED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The line holding byte `offset` of `source`, as a 0-based line number and
/// display text windowed around that offset.
fn line_at_offset(source: &str, offset: usize) -> Option<(u32, String)> {
    let offset = offset.min(source.len());
    let line_index = source.as_bytes()[..offset]
        .iter()
        .filter(|byte| **byte == b'\n')
        .count();
    let line_start = source.as_bytes()[..offset]
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |newline| newline + 1);
    Some((
        u32::try_from(line_index).ok()?,
        snippet_bounds::window_snippet_line(source.lines().nth(line_index)?, offset - line_start),
    ))
}

/// The declaration line of a definition hit: the first line of its symbol
/// range. A definition entry is ranked for that declaration, so showing the
/// first line of the file that merely mentions the name (often a call site or
/// a longer name that contains it) would point the reader at the wrong code.
fn definition_line_from_source(
    file: &Path,
    symbol_range: SymbolOffsetRange,
) -> Option<(u32, String)> {
    let source = request_source_file(file).ok()?;
    line_at_offset(source.utf8()?, symbol_range.start)
}

/// `path`'s bytes from the current request's set, read whole (as
/// `std::fs::read` does) when the set does not hold them yet.
fn request_source_file(path: &Path) -> std::io::Result<Arc<request_files::RequestFile>> {
    let files = request_files::current();
    waits::timed(waits::SearchWait::FileRead, || {
        request_files::read_through(files.as_deref(), path, |path| {
            crate::large_read::counted(
                crate::large_read::Site::SourceFile,
                read_whole_source_file(path),
            )
        })
    })
    .map(|fetched| fetched.file)
}

pub(crate) fn definition_matches_identifier_token(
    candidate: &CandidateResult,
    query: &str,
) -> bool {
    let Some(range) = candidate.symbol_range else {
        return false;
    };
    let Ok(source) = request_source_file(&candidate.path) else {
        return false;
    };
    let Some(symbol) = source.bytes().get(range.start..range.end) else {
        return false;
    };
    definition_identifier_tokens(query)
        .into_iter()
        .any(|token| {
            symbol
                .windows(token.len())
                .any(|window| window == token.as_bytes())
        })
}

/// The identifier-shaped words of `query` that a declaration's text must
/// contain for a natural-language query to keep it as exact evidence.
pub(crate) fn definition_identifier_tokens(query: &str) -> Vec<&str> {
    query
        .split_whitespace()
        .map(|token| {
            token.trim_matches(|character: char| {
                !character.is_alphanumeric()
                    && character != '_'
                    && character != ':'
                    && character != '.'
            })
        })
        .filter(|token| crate::search_b2::router::is_identifier_shaped_token(token))
        .collect()
}

fn identifier_has_code_reference(
    path: &Path,
    identifier: &str,
    parser: &mut crate::parser::FileParser,
) -> bool {
    let Ok(file) = request_source_file(path) else {
        return false;
    };
    let Some(source) = file.utf8() else {
        return false;
    };
    // Search matches may be normalized or variants. They count as code
    // references only if the exact identifier bytes also occur in the source.
    if !source.contains(identifier) {
        return false;
    }
    if let Some(found) = code_references::cached(path, &file, source, identifier, parser) {
        return found;
    }
    code_reference_in_source(path, source, identifier, parser)
}

fn code_reference_in_source(
    path: &Path,
    source: &str,
    identifier: &str,
    parser: &mut crate::parser::FileParser,
) -> bool {
    // Parse the bytes just checked, not a fresh read of the path, so the tree
    // and the text agree even if the file changes meanwhile.
    let Ok((tree, _)) = waits::timed(waits::SearchWait::Parse, || {
        parser.parse_source_text(path, source)
    }) else {
        return false;
    };
    source.match_indices(identifier).any(|(start, _)| {
        let end = start + identifier.len();
        let Some(node) = tree.root_node().descendant_for_byte_range(start, end) else {
            return false;
        };
        if node.start_byte() != start
            || node.end_byte() != end
            || !(node.kind() == "identifier"
                || node.kind().ends_with("_identifier")
                || node.kind() == "constant")
        {
            return false;
        }
        let mut ancestor = Some(node);
        while let Some(node) = ancestor {
            if node.is_error() || node.is_missing() {
                return false;
            }
            ancestor = node.parent();
        }
        true
    })
}

/// Query-time code-reference facts, not syntax trees. Content records retain
/// definitions and call edges, but not every identifier accepted by this check
/// (imports and bare external type names count too).
mod code_references {
    use super::*;
    use std::sync::{Mutex, OnceLock};

    const MAX_BYTES: usize = 2 * 1024 * 1024;
    const MAX_ENTRIES: usize = 512;
    const MAX_FILE_BYTES: usize = 128 * 1024;
    // Includes the map slot, key, Arc, OnceLock, LRU stamp and allocator headers.
    const ENTRY_BYTES: usize = 256;
    type Key = (blake3::Hash, crate::parser::LangId, bool);
    type Names = Vec<Box<str>>;

    struct Entry {
        // None is a small negative entry: oversized or failed collection must
        // go straight to the original predicate on later requests, rather than
        // trying an extra parse before that predicate parses the file itself.
        names: Arc<OnceLock<Option<(Names, usize)>>>,
        bytes: usize,
        used: u64,
    }

    #[derive(Default)]
    struct State {
        entries: HashMap<Key, Entry>,
        bytes: usize,
        clock: u64,
    }

    struct Cache {
        state: Mutex<State>,
        max_bytes: usize,
        max_entries: usize,
    }

    impl Cache {
        fn new(max_bytes: usize, max_entries: usize) -> Self {
            Self {
                state: Mutex::new(State::default()),
                max_bytes,
                max_entries,
            }
        }

        fn evict(state: &mut State) {
            if let Some(key) = state
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(key, _)| *key)
            {
                if let Some(entry) = state.entries.remove(&key) {
                    state.bytes -= entry.bytes;
                }
            }
        }

        fn lookup(
            &self,
            key: Key,
            identifier: &str,
            build: impl FnOnce() -> Option<Names>,
        ) -> Option<bool> {
            let cell = {
                let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                state.clock = state.clock.wrapping_add(1);
                let used = state.clock;
                if let Some(entry) = state.entries.get_mut(&key) {
                    entry.used = used;
                    waits::record_code_references(|counts| counts.hits += 1);
                    Arc::clone(&entry.names)
                } else {
                    waits::record_code_references(|counts| counts.misses += 1);
                    while !state.entries.is_empty()
                        && (state.entries.len() >= self.max_entries
                            || state.bytes + ENTRY_BYTES > self.max_bytes)
                    {
                        Self::evict(&mut state);
                    }
                    let cell = Arc::new(OnceLock::new());
                    state.entries.insert(
                        key,
                        Entry {
                            names: Arc::clone(&cell),
                            bytes: ENTRY_BYTES,
                            used,
                        },
                    );
                    state.bytes += ENTRY_BYTES;
                    cell
                }
            };
            let names = cell.get_or_init(|| {
                build().map(|names| {
                    let bytes = names_bytes(&names);
                    (names, bytes)
                })
            });
            let bytes = names.as_ref().map_or(0, |(_, bytes)| *bytes);
            {
                let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                if let Some(entry) = state
                    .entries
                    .get_mut(&key)
                    .filter(|entry| Arc::ptr_eq(&entry.names, &cell))
                {
                    if entry.bytes == ENTRY_BYTES {
                        entry.bytes += bytes;
                        state.bytes += bytes;
                    }
                }
                while state.bytes > self.max_bytes {
                    Self::evict(&mut state);
                }
            }
            names.as_ref().map(|(names, _)| {
                names
                    .binary_search_by(|name| name.as_ref().cmp(identifier))
                    .is_ok()
            })
        }
    }

    fn names_bytes(names: &Names) -> usize {
        names.capacity() * std::mem::size_of::<Box<str>>()
            + names.iter().map(|name| name.len() + 16).sum::<usize>()
    }

    fn collect(tree: &tree_sitter::Tree, source: &str) -> Option<Names> {
        let mut names = std::collections::BTreeSet::new();
        let mut bytes = 0;
        let mut cursor = tree.walk();
        loop {
            let node = cursor.node();
            // Skipping an error or missing node's subtree prevents accepting
            // identifiers beneath it without rewalking each identifier's parents.
            if !node.is_error() && !node.is_missing() {
                if node.kind() == "identifier"
                    || node.kind().ends_with("_identifier")
                    || node.kind() == "constant"
                {
                    let name = source.get(node.byte_range())?;
                    // The old query uses the smallest node containing exactly
                    // these bytes, not an outer identifier-shaped wrapper.
                    let smallest = tree
                        .root_node()
                        .descendant_for_byte_range(node.start_byte(), node.end_byte())?;
                    if !name.is_empty()
                        && (smallest.kind() == "identifier"
                            || smallest.kind().ends_with("_identifier")
                            || smallest.kind() == "constant")
                    {
                        if names.insert(name) {
                            bytes += name.len() + 16 + std::mem::size_of::<Box<str>>();
                            if bytes > MAX_FILE_BYTES {
                                return None;
                            }
                        }
                    }
                }
                if cursor.goto_first_child() {
                    continue;
                }
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    let names = names.into_iter().map(Box::<str>::from).collect::<Names>();
                    return (names_bytes(&names) <= MAX_FILE_BYTES).then_some(names);
                }
            }
        }
    }

    pub(super) fn cached(
        path: &Path,
        file: &request_files::RequestFile,
        source: &str,
        identifier: &str,
        parser: &mut crate::parser::FileParser,
    ) -> Option<bool> {
        let language = crate::parser::language_for_extension(path)?;
        // Headers try C, C++ and Objective-C; a .c file with the same bytes
        // must not reuse a header's fallback grammar.
        let key = (
            file.digest(),
            language,
            path.extension().is_some_and(|extension| extension == "h"),
        );
        static CACHE: OnceLock<Cache> = OnceLock::new();
        CACHE
            .get_or_init(|| Cache::new(MAX_BYTES, MAX_ENTRIES))
            .lookup(key, identifier, || {
                let (tree, _) = waits::timed(waits::SearchWait::Parse, || {
                    parser.parse_source_text(path, source)
                })
                .ok()?;
                let names = collect(tree, source)?;
                waits::record_code_references(|counts| {
                    counts.names += names.len() as u64;
                    counts.bytes += names_bytes(&names) as u64;
                });
                Some(names)
            })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn code_reference_names_match_the_original_byte_predicate() {
            for (extension, source) in [
                ("rs", "use external::ConnectionReset; fn read(x: ConnectionReset) { let lower_case = x; x.ConnectionReset(); } // CommentOnly\nconst TEXT: &str = \"StringOnly\";\nfn broken( { ErrorOnly }"),
                ("ts", "import { ConnectionReset } from 'StringOnly'; const lower_case: ConnectionReset = value; // CommentOnly\nfunction broken( { ErrorOnly"),
                ("py", "from external import ConnectionReset\ndef lower_case(x: ConnectionReset):\n    return x\n# CommentOnly\ns = 'StringOnly'\n"),
                ("rb", "require 'StringOnly'\nConnectionReset = ExternalType.new\n# CommentOnly\ndef lower_case; ConnectionReset; end\n"),
                ("h", "namespace outer { class ConnectionReset {}; } // CommentOnly\n"),
                ("rs", "fn unicode(Éclair: usize) { let lower_case = Éclair; }\n"),
            ] {
                let path = PathBuf::from(format!("fixture.{extension}"));
                let mut parser = crate::parser::FileParser::new();
                let (tree, _) = parser.parse_source_text(&path, source).unwrap();
                let names = collect(tree, source).unwrap();
                let mut saw_true = false;
                let mut saw_false = false;
                for identifier in ["ConnectionReset", "lower_case", "CommentOnly", "StringOnly", "ErrorOnly", "ExternalType", "Éclair", "Connection", "Reset", "value"] {
                    let expected = code_reference_in_source(&path, source, identifier, &mut parser);
                    saw_true |= expected;
                    saw_false |= !expected;
                    assert_eq!(names.binary_search_by(|name| name.as_ref().cmp(identifier)).is_ok(), expected, "{extension}: {identifier}");
                }
                assert!(saw_true && saw_false, "fixture.{extension} must exercise both predicate answers");
            }
        }

        #[test]
        fn code_reference_cache_reuses_content_but_separates_grammar_and_edits() {
            let source = "fn CachedParseMarker(x: ExternalCacheType) { x; } // CommentCacheOnly";
            let file = test_bridge::search::unshared_request_file(source.as_bytes().to_vec(), None);
            let mut parser = crate::parser::FileParser::new();
            let before = crate::parser::work_counters::tree_parses();
            assert_eq!(
                cached(
                    Path::new("first.rs"),
                    &file,
                    source,
                    "ExternalCacheType",
                    &mut parser
                ),
                Some(true)
            );
            let after = crate::parser::work_counters::tree_parses();
            assert_eq!(after, before + 1);
            let mut fresh = crate::parser::FileParser::new();
            assert_eq!(
                cached(
                    Path::new("second.rs"),
                    &file,
                    source,
                    "CommentCacheOnly",
                    &mut fresh
                ),
                Some(false)
            );
            assert_eq!(crate::parser::work_counters::tree_parses(), after);
            // A Rust-looking name in a Python comment is not a Python identifier.
            let text = "# fn CachedGrammarMarker() {}";
            let bytes = test_bridge::search::unshared_request_file(text.as_bytes().to_vec(), None);
            for extension in ["rs", "py", "h", "c"] {
                let path = PathBuf::from(format!("same.{extension}"));
                assert_eq!(
                    cached(&path, &bytes, text, "CachedGrammarMarker", &mut fresh),
                    Some(code_reference_in_source(
                        &path,
                        text,
                        "CachedGrammarMarker",
                        &mut parser
                    ))
                );
            }
            let changed = "// ExternalCacheType";
            let bytes =
                test_bridge::search::unshared_request_file(changed.as_bytes().to_vec(), None);
            assert_eq!(
                cached(
                    Path::new("first.rs"),
                    &bytes,
                    changed,
                    "ExternalCacheType",
                    &mut fresh
                ),
                Some(false)
            );
        }

        #[test]
        fn code_reference_substring_rejection_does_not_parse() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("absent.rs");
            std::fs::write(&path, "fn unrelated() {} // connection_reset").unwrap();
            let before = crate::parser::work_counters::tree_parses();
            assert!(!identifier_has_code_reference(
                &path,
                "ConnectionReset",
                &mut crate::parser::FileParser::new()
            ));
            assert_eq!(crate::parser::work_counters::tree_parses(), before);
        }

        #[test]
        fn code_reference_cache_single_flights_and_keeps_lru_bounds() {
            let cache = Cache::new(ENTRY_BYTES * 3, 2);
            let builds = AtomicUsize::new(0);
            let key = |n: u8| (blake3::hash(&[n]), crate::parser::LangId::Rust, false);
            std::thread::scope(|scope| {
                for _ in 0..8 {
                    let cache = &cache;
                    let builds = &builds;
                    scope.spawn(move || {
                        assert_eq!(
                            cache.lookup(key(0), "Marker", || {
                                builds.fetch_add(1, Ordering::SeqCst);
                                Some(vec![Box::from("Marker")])
                            }),
                            Some(true)
                        )
                    });
                }
            });
            assert_eq!(builds.load(Ordering::SeqCst), 1);
            cache.lookup(key(1), "", || Some(Vec::new()));
            cache.lookup(key(0), "Marker", || panic!("LRU hit must reuse names"));
            cache.lookup(key(2), "", || Some(Vec::new()));
            let state = cache.state.lock().unwrap();
            assert!(state.entries.contains_key(&key(0)));
            assert!(!state.entries.contains_key(&key(1)));
            assert!(state.entries.len() <= 2);
            assert!(state.bytes <= ENTRY_BYTES * 3);
        }

        #[test]
        fn code_reference_oversized_name_sets_keep_the_original_fallback() {
            let mut source = (0..6000)
                .map(|i| format!("fn LargeMarker{i}() {{}}\n"))
                .collect::<String>();
            // Exceed FileParser's tree-reuse limit too, so an accidental second
            // parse cannot be hidden by its request-local tree cache.
            source.push_str("/*");
            source.extend(std::iter::repeat_n(
                ' ',
                crate::cache_freshness::CONTENT_HASH_SIZE_CAP as usize,
            ));
            source.push_str("*/\n");
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("large.rs");
            std::fs::write(&path, source).unwrap();
            for lookup in 0..2 {
                let mut parser = crate::parser::FileParser::new();
                let before = crate::parser::work_counters::tree_parses();
                assert!(identifier_has_code_reference(
                    &path,
                    "LargeMarker5999",
                    &mut parser
                ));
                let parses = crate::parser::work_counters::tree_parses() - before;
                if lookup == 0 {
                    assert!((1..=2).contains(&parses));
                } else {
                    assert_eq!(parses, 1, "negative entry must skip name-set collection");
                }
            }
        }
    }
}

/// The query exactly as the caller sent it. Routes may rewrite the query they
/// rank (the code-literal route strips its quotes, and a zero-result
/// escalation reruns a regex or literal query as natural language); the
/// reranker's prose gate classifies this original text instead.
fn public_query(req: &RawRequest) -> &str {
    req.params
        .get("query")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
}

/// Whether ranking `plan` verifies exact evidence against the trigram index,
/// so a trigram index that is still loading is worth waiting for.
fn plan_needs_exact_index(plan: &extensions::LanePlan<'_>) -> bool {
    plan.contains(SearchLaneKind::Exact)
        || plan.shape == SearchShape::Identifier
        || plan.query_facts.has_identifier_token
}

fn take_semantic_preview(
    metadata: &mut HashMap<PathBuf, HybridResult>,
    ranked_path: &Path,
) -> Option<HybridResult> {
    #[cfg(windows)]
    return take_windows_semantic_preview(metadata, ranked_path);
    #[cfg(not(windows))]
    metadata.remove(ranked_path)
}

#[cfg(any(windows, test))]
fn take_windows_semantic_preview(
    metadata: &mut HashMap<PathBuf, HybridResult>,
    ranked_path: &Path,
) -> Option<HybridResult> {
    if let Some(preview) = metadata.remove(ranked_path) {
        return Some(preview);
    }
    // Views and lexical candidates can spell the same Windows file with
    // different separators or a canonicalize-produced verbatim prefix.
    // PathBuf equality then misses the symbol attached to a lexical winner.
    // Normalize only this presentation lookup: changing candidate paths would
    // change fusion identities and re-key downstream stores.
    let ranked_key = crate::windows_path::normalize_windows_path(ranked_path);
    let semantic_path = metadata
        .keys()
        .filter(|path| crate::windows_path::normalize_windows_path(path) == ranked_key)
        .min()
        .cloned()?;
    metadata.remove(&semantic_path)
}

fn run_engine_ranking(
    request_id: &str,
    ctx: &AppContext,
    project_root: &Path,
    query: &str,
    public_query: &str,
    include_tests: bool,
    semantic_results: Vec<SemanticResult>,
    page_request: paging::ValidatedPageRequest,
    extensions: &dyn extensions::SearchExtensions,
    plan: &extensions::LanePlan<'_>,
    borrowed_index: Option<(&SearchIndex, &GenerationToken)>,
    split: Option<&SplitEngineInput<'_>>,
) -> Result<EngineRanking, String> {
    use crate::commands::data_search::TextIndex;
    use blocks::{BlockBuilder, CanonicalLane, CanonicalListKey, LaneCandidate, BLOCK_DEPTHS};
    use confidence::{Confidence, ConfidenceEngine};
    use lexical_lane::CanonicalLexicalLane;
    use provenance::ObservedProvenance;
    use scoring::ScoringPolicy;
    use telemetry::{ConfidenceTelemetry, TelemetryAssembler, TelemetryRun};
    use trailer::{ExactPassState, SearchTrailer};

    // Published roots read their store's text plane. Only an unpublished
    // external pattern request supplies an ephemeral, bounded corpus here.
    let data_text = borrowed_index
        .is_none()
        .then(|| crate::commands::data_search::DataText::ready(ctx))
        .flatten();
    if let Some(text) = &data_text {
        text.note_read(request_id);
    }
    // Semantic readiness can admit a request before the borrowed search index
    // finishes loading. Wait up to the first-search budget before exact
    // verification falls back to filesystem search, without holding the search
    // index's read lock.
    if borrowed_index.is_none() && data_text.is_none() && plan_needs_exact_index(plan) {
        use extensions::ReadinessSource as _;
        if (RuntimeReadinessSource { ctx }).bounded_first_search_wait()
            == extensions::ReadinessWait::Cancelled
        {
            return Err("request_cancelled".to_string());
        }
    }
    let empty_index = SearchIndex::new();
    let index = borrowed_index
        .map(|(index, _)| index)
        .unwrap_or(&empty_index);
    // When the data layer's meaning plane served the semantic lane, the
    // generation names its vectors too, so a fill that lands is never served
    // a list (or an exact pass) cached over the vectors before it.
    let meaning_generation = borrowed_index
        .is_none()
        .then(|| plan.readiness.retained().data_meaning())
        .flatten()
        .map(|meaning| meaning.generation());
    let with_meaning = |generation: String| match &meaning_generation {
        Some(meaning) => format!("{generation}|{meaning}"),
        None => generation,
    };
    let generation = data_text
        .as_ref()
        .map(|text| GenerationToken::new_with_str(&with_meaning(text.generation())))
        .or_else(|| borrowed_index.map(|(_, generation)| generation.clone()))
        .unwrap_or_else(|| {
            GenerationToken::new_with_str(&with_meaning(format!(
                "no-text-index:{}",
                ctx.semantic_index_rx_generation()
            )))
        });
    let index_ready = data_text.is_some() || index.is_ready();
    let snapshot = index.snapshot();
    let text_index = match &data_text {
        Some(text) => TextIndex::Data(text),
        None => TextIndex::Snapshot(&snapshot),
    };
    let lexical_cost = telemetry::CostPhase::start("lexical");
    let content_tokens = query_shape::extract_content_tokens(query);
    let token_refs = content_tokens
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let query_trigrams = crate::search_index::query_trigrams_from_tokens(&token_refs);
    // The lexical lane still ranks by the query's words, but only the tokens the
    // exact lane accepts may promote a lexical candidate to exact evidence; a
    // hyphenated literal has none, so only a file holding the whole string can.
    let exactness_tokens = exact_lane::exact_verification_tokens(query);
    let qualified_content = split.is_none()
        && public_query.trim() == query.trim()
        && exact_lane::is_qualified_name(query);
    let candidate_filter = folder_scope::candidates(project_root, include_tests);
    let mut index_disclosures = split
        .map(|split| split.patterns.index_read_gaps.clone())
        .unwrap_or_default();
    let lexical = match CanonicalLexicalLane::from_text_index(
        text_index,
        &query_trigrams,
        Some(&candidate_filter),
        lexical_lane::LEXICAL_ENUMERATION_LIMIT,
    ) {
        Ok(lane) => lane,
        Err(lexical_lane::LexicalLaneError::PostingRead(reason)) => {
            index_disclosures.push(reason);
            CanonicalLexicalLane::from_scored_candidates(
                Vec::new(),
                lexical_lane::LEXICAL_ENUMERATION_LIMIT,
            )
            .map_err(|error| error.to_string())?
        }
        Err(error) => return Err(error.to_string()),
    };
    let lexical_scores = lexical
        .canonical_order()
        .iter()
        .map(|candidate| (candidate.result.path.clone(), candidate.raw_score))
        .collect::<HashMap<_, _>>();
    let lexical_candidates = lexical
        .canonical_order()
        .iter()
        .map(|candidate| candidate.result.clone())
        .collect::<Vec<_>>();
    let declaration = crate::search_b2::router::declaration_name(public_query).is_some();
    let lexical_verifications = lexical
        .canonical_order()
        .iter()
        .take(lexical_lane::LEXICAL_ENUMERATION_LIMIT)
        .filter_map(|candidate| {
            if declaration {
                return None;
            }
            let (exact, occurrences, window_lines) =
                lexical_candidate_exactness(&candidate.result.path, query, &exactness_tokens);
            if !exact {
                return None;
            }
            let evidence = if occurrences > 0 {
                let mut phrase = EvidenceDescriptor::for_e1(occurrences, true, false);
                phrase.qualified_literal = qualified_content;
                phrase
            } else {
                EvidenceDescriptor::for_e2(window_lines?, true, false)
            };
            Some(CandidateResult::new_exact(
                candidate.result.path.clone(),
                None,
                evidence,
            ))
        })
        .collect::<Vec<_>>();
    let exact_input = plan.exact_input.as_deref().unwrap_or(query);
    drop(lexical_cost);
    let exact_cost = telemetry::CostPhase::start("exact_and_path");
    let retain_definition_evidence = declaration
        || plan.shape == SearchShape::Identifier
        || (plan.shape == SearchShape::NaturalLanguage && plan.query_facts.has_identifier_token);
    // The exact pass reads only files able to hold evidence kept below, so its
    // scope mirrors the declaration filtering applied to its candidates.
    let exact_scope = if declaration {
        exact_lane::ExactEvidenceScope::Declaration
    } else if plan.shape == SearchShape::Identifier {
        exact_lane::ExactEvidenceScope::All
    } else if retain_definition_evidence {
        exact_lane::ExactEvidenceScope::DefinitionsMentioning(
            definition_identifier_tokens(query)
                .into_iter()
                .map(str::to_string)
                .collect(),
        )
    } else {
        exact_lane::ExactEvidenceScope::PhraseAndWindow
    };
    let mut exact_disclosures = Vec::new();
    let mut exact_candidates =
        if plan.contains(SearchLaneKind::Exact) || plan.shape == SearchShape::Identifier {
            let outcome = exact_lane::ExactLane::with_memo(ctx.search_exact_memo())
                .search_scoped_index(
                    index_ready.then_some(text_index),
                    project_root,
                    generation.clone(),
                    exact_input,
                    include_tests,
                    0,
                    usize::MAX,
                    None,
                    &exact_scope,
                )
                .map_err(|error| error.to_string())?;
            if let Some(disclosure) = outcome.bound_disclosure {
                exact_disclosures.push(disclosure);
            }
            outcome.results
        } else {
            Vec::new()
        };
    if plan.shape == SearchShape::NaturalLanguage && plan.query_facts.has_identifier_token {
        let lane = exact_lane::ExactLane::with_memo(ctx.search_exact_memo());
        let mut reference_parser = crate::parser::FileParser::new();
        let declaration_request = query.split_whitespace().any(|word| {
            matches!(
                word.trim_matches(|ch: char| !ch.is_alphanumeric())
                    .to_ascii_lowercase()
                    .as_str(),
                "defined" | "definition" | "declaration"
            )
        });
        let agreed_path = (!declaration_request && plan.query_facts.embedded_span.is_none())
            .then(|| lexical.canonical_order().first())
            .flatten()
            .filter(|lexical| {
                semantic_results
                    .iter()
                    .max_by(|a, b| a.score.total_cmp(&b.score))
                    .is_some_and(|semantic| semantic.file == lexical.result.path)
            })
            .map(|candidate| &candidate.result.path);
        for fact in crate::search_b2::router::identifier_shaped_tokens(query) {
            // Capitalized camel-case words can name products, not code in this
            // project. Keep real external code references (including imported
            // types and qualified enum variants), but do not give occurrences
            // confined to prose, comments or strings exact priority.
            let undeclared_word = plan.query_facts.embedded_span.is_none()
                && fact
                    .bytes()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_uppercase())
                && fact.bytes().all(|ch| ch.is_ascii_alphanumeric())
                && !exact_candidates.iter().any(|candidate| {
                    candidate.evidence.kind == EvidenceKind::Definition
                        && definition_matches_identifier_token(candidate, &fact)
                });
            let mut fact_inputs = vec![(fact.clone(), true)];
            fact_inputs.extend(
                extensions
                    .variants(extensions::Token {
                        index: 0,
                        text: &fact,
                    })
                    .into_iter()
                    .map(|variant| (variant.text, false)),
            );
            for (fact_input, exact_form) in fact_inputs {
                // Only phrase evidence is kept from these passes.
                let outcome = lane
                    .search_scoped_index(
                        index_ready.then_some(text_index),
                        project_root,
                        generation.clone(),
                        &fact_input,
                        include_tests,
                        0,
                        usize::MAX,
                        None,
                        &exact_lane::ExactEvidenceScope::Phrase,
                    )
                    .map_err(|error| error.to_string())?;
                if let Some(disclosure) = outcome.bound_disclosure {
                    exact_disclosures.push(disclosure);
                }
                let mut fact_candidates = outcome.results;
                fact_candidates.retain(|candidate| candidate.evidence.kind == EvidenceKind::E1);
                for candidate in &mut fact_candidates {
                    candidate.evidence.exact_form = exact_form;
                    candidate.evidence.prose_lane_agreement =
                        agreed_path.is_some_and(|path| *path == candidate.path);
                }
                let has_code_reference = undeclared_word
                    && fact_candidates.iter().any(|candidate| {
                        identifier_has_code_reference(
                            &candidate.path,
                            &fact_input,
                            &mut reference_parser,
                        )
                    });
                fact_candidates.retain(|candidate| {
                    !undeclared_word
                        || has_code_reference
                        || candidate.evidence.prose_lane_agreement
                });
                exact_candidates.extend(fact_candidates);
            }
        }
    }
    if !retain_definition_evidence {
        exact_candidates.retain(|candidate| candidate.evidence.kind != EvidenceKind::Definition);
    } else if !declaration && plan.shape == SearchShape::NaturalLanguage {
        exact_candidates.retain(|candidate| {
            candidate.evidence.kind != EvidenceKind::Definition
                || definition_matches_identifier_token(candidate, query)
        });
    }
    exact_candidates.extend(lexical_verifications);
    if let Some(member) = exact_lane::qualified_member_name(exact_input) {
        for candidate in &mut exact_candidates {
            if candidate.evidence.kind == EvidenceKind::Definition {
                let relative = project_relative_path(&candidate.path, project_root);
                candidate.evidence.receiver_in_path = member.path_names_receiver(relative);
            }
        }
    }
    exact_candidates.sort_by(score_free_r3_cmp);
    // The ranked unit is the file: after the comparator has put the most
    // specific evidence first (a bounded declaration span above a file-level
    // phrase hit), only the leading candidate per path survives. Keying on the
    // span as well let one file occupy two rows once declaration evidence
    // arrived beside the file-level hit, which broke the one-file-per-page
    // contract and rendered the same file twice.
    let mut seen_exact = HashSet::new();
    exact_candidates.retain(|candidate| seen_exact.insert(candidate.path.clone()));
    let exact_match_files = exact_candidates.len();
    let not_found = (plan.shape == SearchShape::Identifier
        && exact_candidates.is_empty()
        && exact_disclosures.is_empty()
        && index_disclosures.is_empty()
        && index_ready)
        .then(|| nearest_names::looked_up_identifiers(exact_input))
        .flatten()
        .filter(|identifiers| {
            // Absence is checked over every indexed file, tests included: a name
            // that only a test uses still exists, and the ordinary ranking says
            // more about it than a not-found answer would.
            identifiers.iter().all(|identifier| {
                let in_folder = folder_scope::predicate();
                let filter = folder_scope::folder().map(|_| &in_folder as &dyn Fn(&Path) -> bool);
                text_index
                    .whole_corpus_exact_pass(identifier, project_root, filter)
                    .map(|matches| matches.is_empty())
                    .unwrap_or_else(|error| {
                        index_disclosures.push(error.to_string());
                        false
                    })
            })
        })
        .map(|identifiers| {
            let target = identifiers.last().expect("at least one identifier");
            nearest_names::NotFoundAnswer {
                query: exact_lane::exact_phrase(exact_input).to_string(),
                names: nearest_names::nearest_names(
                    target,
                    lexical_candidates
                        .iter()
                        .map(|candidate| candidate.path.as_path()),
                ),
            }
        });
    // A code literal that no indexed file contains (tests included) gets the
    // same kind of answer: the reply says so first, and the files that only
    // share its words are labelled similar rather than presented as matches.
    // Phrases shorter than a trigram cannot be checked, so they get no claim.
    //
    // Exact evidence alone does not show the literal is present: a
    // declaration or mention of one of its words (`bash_wait_detach = true`
    // for `bash_wait_detach(`) is exact evidence too. A file counts only when
    // its text holds the whole literal, punctuation included, compared the way
    // the exact lane compares phrases (case and runs of whitespace ignored).
    // Only a settled absence makes the claim; see `literal_presence`.
    let literal_absent = (not_found.is_none()
        && plan.shape == SearchShape::CodeLiteral
        && exact_disclosures.is_empty()
        && index_ready)
        .then(|| exact_lane::exact_phrase(exact_input))
        .filter(|phrase| phrase.len() >= 3)
        .filter(|phrase| {
            match literal_presence(
                ctx,
                text_index,
                project_root,
                &generation,
                phrase,
                &exact_candidates,
            ) {
                Ok(presence) => presence == memo::LiteralPresence::Absent,
                Err(error) => {
                    index_disclosures.push(error.to_string());
                    false
                }
            }
        })
        .map(str::to_string);

    let excluded_test_name_match = Cell::new(false);
    let path_lookup_candidates = if plan.contains(SearchLaneKind::PathLookup) {
        let query_path_tokens = query
            .split_whitespace()
            .map(|token| {
                token.trim_matches(|ch: char| {
                    !ch.is_alphanumeric()
                        && ch != '.'
                        && ch != '_'
                        && ch != '-'
                        && ch != '/'
                        && ch != '\\'
                })
            })
            .filter(|token| token.contains('.'))
            .collect::<Vec<_>>();
        path_lookup_paths(
            ctx,
            data_text.as_ref(),
            project_root,
            &query_path_tokens,
            &|path| {
                let allowed = candidate_filter(path);
                // A stale indexed path would not be admitted even with tests enabled.
                if !excluded_test_name_match.get()
                    && !path_allowed_by_include_tests(path, project_root, include_tests)
                    && folder_scope::checksum_allowed(path)
                    && path
                        .symlink_metadata()
                        .is_ok_and(|metadata| metadata.is_file())
                {
                    excluded_test_name_match.set(true);
                }
                allowed
            },
        )
        .into_iter()
        .map(|path| {
            CandidateResult::new_exact(path, None, EvidenceDescriptor::for_e1(1, true, false))
        })
        .collect()
    } else {
        Vec::new()
    };
    let path_scope =
        (!path_lookup_candidates.is_empty() && plan.query_facts.has_path_token).then(|| {
            path_lookup_candidates
                .iter()
                .map(|candidate| {
                    std::fs::canonicalize(&candidate.path)
                        .unwrap_or_else(|_| candidate.path.clone())
                })
                .collect::<HashSet<_>>()
        });
    if let Some(path_scope) = &path_scope {
        let (mut in_scope, out_of_scope): (Vec<_>, Vec<_>) =
            exact_candidates.into_iter().partition(|candidate| {
                let path = std::fs::canonicalize(&candidate.path)
                    .unwrap_or_else(|_| candidate.path.clone());
                path_scope.contains(&path)
            });
        in_scope.extend(out_of_scope);
        exact_candidates = in_scope;
    }

    let audit_enabled = recall_audit::enabled();
    drop(exact_cost);
    let fusion_cost = telemetry::CostPhase::start("fusion");
    // The audit keeps every semantic chunk the lane returned, because the loop
    // below lets only each file's best chunk into the ranking.
    let audit_semantic_chunks =
        (audit_enabled && plan.contains(SearchLaneKind::Semantic)).then(|| {
            semantic_results
                .iter()
                .map(recall_audit::AuditChunk::from_result)
                .collect::<Vec<_>>()
        });
    let mut semantic_metadata = HashMap::new();
    let mut semantic_symbol_previews = HashMap::new();
    let mut seen_semantic_paths = HashSet::new();
    let mut prepared_semantic = Vec::new();
    for result in semantic_results {
        let path = result.file.clone();
        let preview = HybridResult {
            file: result.file.clone(),
            name: result.name.clone(),
            kind: result.kind,
            start_line: result.start_line,
            end_line: result.end_line,
            exported: result.exported,
            score: result.score,
            source: "semantic",
            semantic_score: Some(result.score),
            lexical_score: None,
            hybrid_boosted: false,
            exact: false,
            textual_evidence: false,
            fusion_score: 0.0,
            snippet: result.snippet.clone(),
        };
        semantic_metadata
            .entry(path.clone())
            .or_insert_with(|| preview.clone());
        if !matches!(preview.kind, SymbolKind::FileSummary) {
            semantic_symbol_previews
                .entry(path.clone())
                .or_insert(preview);
        }
        if seen_semantic_paths.insert(path.clone()) {
            prepared_semantic.push(CandidateResult {
                path,
                symbol_range: None,
                evidence: EvidenceDescriptor::for_non_exact(false, false),
                fusion_score: None,
                lane_score: Some(result.score),
                best_lane: Some(SearchLaneKind::Semantic),
            });
        }
    }

    let mut identifier_exact_capped = false;
    let lexical_execution_candidates =
        if plan.shape == SearchShape::Identifier && !plan.contains(SearchLaneKind::Symbol) {
            let fallback_depth = BLOCK_DEPTHS
                .iter()
                .copied()
                .find(|depth| (*depth as u64) >= page_request.interval_end())
                .unwrap_or_else(|| *BLOCK_DEPTHS.last().expect("block depths are non-empty"));
            identifier_exact_capped = exact_candidates.len() > fallback_depth;
            let bounded_exact = exact_candidates
                .iter()
                .take(fallback_depth)
                .cloned()
                .collect::<Vec<_>>();
            let exact_identities = bounded_exact
                .iter()
                .map(|candidate| (candidate.path.clone(), candidate.symbol_range))
                .collect::<HashSet<_>>();
            bounded_exact
                .into_iter()
                .chain(
                    lexical_candidates
                        .iter()
                        .filter(|candidate| {
                            !exact_identities
                                .contains(&(candidate.path.clone(), candidate.symbol_range))
                        })
                        .cloned(),
                )
                .collect()
        } else {
            lexical_candidates.clone()
        };

    let mut anchored_admission = (0, 0);
    let mut registry = LaneRegistry::new();
    // Every file a query lane carries, so the admission lane carries only
    // definitions the query did not enumerate at all (see below).
    let mut query_paths = HashSet::new();
    // The selective definitions with query relevance of their own: their
    // semantic cosine (from the request) or their lexical score for the
    // query, relative to the best of each.
    let qualified_definitions = split
        .map(|split| {
            let top_lexical = lexical
                .canonical_order()
                .first()
                .map(|candidate| candidate.raw_score);
            split
                .patterns
                .selective_definitions()
                .into_iter()
                .map(|definition| definition.path.clone())
                .filter(|path| {
                    let lexical_score = text_index
                        .lexical_rank_at_depth(
                            &query_trigrams,
                            Some(&|candidate: &Path| candidate == path.as_path()),
                            1,
                        )
                        .unwrap_or_else(|error| {
                            index_disclosures.push(error.to_string());
                            Vec::new()
                        })
                        .first()
                        .map(|(_, score)| *score);
                    split_query::has_query_relevance(
                        split.definition_cosines.get(path).copied(),
                        split.top_cosine,
                        lexical_score,
                        top_lexical,
                    )
                })
                .collect::<HashSet<_>>()
        })
        .unwrap_or_default();
    let mut admission_paths = Vec::new();
    for (kind, candidates) in [
        (SearchLaneKind::Symbol, &exact_candidates),
        (SearchLaneKind::Exact, &exact_candidates),
        (SearchLaneKind::Lexical, &lexical_execution_candidates),
        (SearchLaneKind::Semantic, &prepared_semantic),
        (SearchLaneKind::PathLookup, &path_lookup_candidates),
    ] {
        if plan.executed_callbacks.contains(&kind) {
            query_paths.extend(candidates.iter().map(|candidate| candidate.path.clone()));
        }
    }
    for kind in &plan.executed_callbacks {
        let lane: Arc<dyn SearchLane> = match kind {
            SearchLaneKind::Symbol => Arc::new(PreparedEngineLane {
                kind: *kind,
                candidates: exact_candidates.clone(),
            }),
            SearchLaneKind::Exact => Arc::new(PreparedEngineLane {
                kind: *kind,
                candidates: exact_candidates.clone(),
            }),
            SearchLaneKind::Anchored => {
                let anchored = anchored_lane::AnchoredLane::new();
                let executed = match &data_text {
                    Some(text) => {
                        anchored.execute_on_data_view(text, project_root, query, include_tests)
                    }
                    None => anchored.execute_with_admission_report(
                        &index,
                        project_root,
                        query,
                        include_tests,
                    ),
                };
                let (candidates, examined, excluded) = match executed {
                    Ok(result) => result,
                    Err(error) => {
                        index_disclosures.push(error.to_string());
                        (Vec::new(), 0, 0)
                    }
                };
                anchored_admission = (examined, excluded);
                query_paths.extend(candidates.iter().map(|candidate| candidate.path.clone()));
                Arc::new(PreparedEngineLane {
                    kind: *kind,
                    candidates,
                })
            }
            SearchLaneKind::Lexical => Arc::new(PreparedEngineLane {
                kind: *kind,
                candidates: lexical_execution_candidates.clone(),
            }),
            SearchLaneKind::Semantic => Arc::new(PreparedEngineLane {
                kind: *kind,
                candidates: prepared_semantic.clone(),
            }),
            SearchLaneKind::PathLookup => Arc::new(PreparedEngineLane {
                kind: *kind,
                candidates: path_lookup_candidates.clone(),
            }),
            SearchLaneKind::PatternDefinition => {
                // The plan appends this lane last, so every query lane's
                // candidates are known here.
                if let Some(split) = split {
                    admission_paths = split.patterns.admission_definers(&query_paths);
                }
                Arc::new(PreparedEngineLane {
                    kind: *kind,
                    candidates: split_query::PatternList::admission_candidates(&admission_paths),
                })
            }
            _ => Arc::new(PreparedEngineLane {
                kind: *kind,
                candidates: Vec::new(),
            }),
        };
        register_lane(&mut registry, lane);
    }

    let input = LaneInput {
        query,
        shape: plan.shape,
        root: project_root,
        include_tests,
        index: &index,
    };
    let mut executions = Vec::new();
    let mut callback_counts = HashMap::new();
    for kind in &plan.executed_callbacks {
        let lane = registry
            .get(*kind)
            .ok_or_else(|| format!("selected callback {kind} was not registered"))?;
        let execution = match extensions.execute_lane(lane.as_ref(), &input) {
            Ok(execution) => execution,
            Err(error) => {
                index_disclosures.push(format!("{kind} index source unavailable: {error}"));
                continue;
            }
        };
        *callback_counts.entry(*kind).or_insert(0usize) += 1;
        if execution.kind != *kind {
            return Err(format!(
                "selected callback {kind} returned execution for {}",
                execution.kind
            ));
        }
        if plan.selected_lanes.contains(kind) {
            executions.push(execution);
        }
    }

    if !index_disclosures.is_empty() && executions.is_empty() {
        return Err(index_disclosures.join("; "));
    }
    let mut canonical_descriptors = HashMap::new();
    for candidate in executions
        .iter()
        .flat_map(|execution| execution.candidates.iter())
        .filter(|candidate| candidate.evidence.tier == EvidenceTier::NonExact)
    {
        canonical_descriptors
            .entry((candidate.path.clone(), candidate.symbol_range))
            .and_modify(|(exact_form, generated): &mut (bool, bool)| {
                *exact_form |= candidate.evidence.exact_form;
                *generated &= candidate.evidence.generated;
            })
            .or_insert((candidate.evidence.exact_form, candidate.evidence.generated));
    }

    let mut data_files = data_file::DataFileClassifier::new(project_root, query);
    let mut lanes = Vec::new();
    for execution in executions {
        let candidates = execution
            .candidates
            .into_iter()
            .map(|candidate| {
                let is_test = path_is_hidden_test_file(&candidate.path, project_root);
                match candidate.evidence.tier {
                    EvidenceTier::Exact => {
                        let mut evidence = candidate.evidence;
                        evidence.data_file = data_files.demote(&candidate.path);
                        LaneCandidate::exact(
                            candidate.path,
                            candidate.symbol_range,
                            evidence,
                            is_test,
                        )
                    }
                    EvidenceTier::NonExact => {
                        let (exact_form, generated) = canonical_descriptors
                            .get(&(candidate.path.clone(), candidate.symbol_range))
                            .copied()
                            .expect("every non-exact candidate has a canonical descriptor");
                        LaneCandidate::non_exact(
                            candidate.path,
                            candidate.symbol_range,
                            EvidenceDescriptor::for_non_exact(exact_form, generated),
                            candidate
                                .lane_score
                                .expect("prepared non-exact candidates carry a raw lane score"),
                            is_test,
                        )
                    }
                }
            })
            .collect::<Vec<_>>();
        // Exact-tier candidates carry the data flag into the comparator; in a
        // scored lane the flag has no comparator field, so data candidates are
        // demoted by lane position instead, which lowers their fusion score.
        // The pattern lanes are already ordered with data files last by the
        // regex route's file classes, and their positions must stay those of
        // the pattern ranking.
        let candidates = if execution.kind.is_scored()
            && !SearchLaneKind::PATTERN_LANES.contains(&execution.kind)
        {
            data_file::demote_data_candidates(candidates, |path| data_files.demote(path))
        } else {
            candidates
        };
        lanes.push(
            CanonicalLane::new(execution.kind, candidates).map_err(|error| error.to_string())?,
        );
    }

    let key = CanonicalListKey {
        project_root: project_root.to_path_buf(),
        search_folder: folder_scope::folder().as_deref().map(Path::to_path_buf),
        snapshot_generation: generation.as_str().to_string(),
        normalized_query: exact_lane::normalize_exact_phrase(query),
        include_tests,
        split: split.map(|split| split.identity.clone()),
    };
    let policy = ScoringPolicy::from_plan_table(&PlanTable::running_table(), plan.shape)
        .and_then(|policy| match split {
            Some(_) => split_query::with_admission_lane(policy),
            None => Ok(policy),
        })
        .map_err(|error| error.to_string())?;
    let builder = BlockBuilder::new(key, policy, lanes).map_err(|error| error.to_string())?;
    let mut page =
        paging::serve_public_page(&builder, page_request).map_err(|error| error.to_string())?;
    paging::apply_query_order(
        &mut page.reply,
        page_request,
        path_scope.as_ref(),
        qualified_content,
    );
    // A split request takes the entries only its admission lane carried out
    // of the first block before the optional rerank, so the rerank sees the
    // same head as the query alone; the pattern places them afterwards.
    let admitted = admission_paths.iter().collect::<HashSet<_>>();
    let mut carried_by_admission = Vec::new();
    if split.is_some() {
        if let Some(block) = page
            .reply
            .canonical_list
            .blocks
            .iter_mut()
            .find(|block| block.tier_index == 0)
        {
            let (carried, query_entries): (Vec<_>, Vec<_>) = std::mem::take(&mut block.entries)
                .into_iter()
                .partition(|entry| admitted.contains(&entry.result.path));
            block.entries = query_entries;
            carried_by_admission = carried;
        }
    }
    // Optional cross-encoder rerank of the head of the first canonical block
    // (off unless `search.rerank` selects a backend). The first request for a
    // list commits the order (or the decision to skip) and later pages of the
    // same list reuse it. It re-cuts the page itself, before anything reads
    // the page.
    drop(fusion_cost);
    let rerank_cost = telemetry::CostPhase::start("rerank");
    let rerank_note = waits::timed(waits::SearchWait::Rerank, || {
        rerank::rerank_page(
            ctx,
            &mut page.reply,
            page_request.offset(),
            page_request.top_k(),
            rerank::RerankRequest {
                search: &ctx.config().search,
                backend: rerank::installed_backend(ctx),
                project_root,
                prose: Some(query),
                public_query,
                path_scope: path_scope.as_ref(),
            },
        )
    })?;
    let rerank_note = meaning_off::rerank_note(rerank_note);
    drop(rerank_cost);
    let fusion_cost = telemetry::CostPhase::start("fusion");
    // A split request then reorders the first block, which every request
    // builds, before any page is cut from it (see
    // `split_query::query_primary_order`), so every page size and offset sees
    // one order.
    let semantic_absent =
        !plan.selected_lanes.contains(&SearchLaneKind::Semantic) || prepared_semantic.is_empty();
    let split_placements = split.and_then(|split| {
        let block = page
            .reply
            .canonical_list
            .blocks
            .iter_mut()
            .find(|block| block.tier_index == 0)?;
        let query_count = block.entries.len();
        block.entries.append(&mut carried_by_admission);
        let candidates = block
            .entries
            .iter()
            .enumerate()
            .map(|(entry, candidate)| split_query::BaseCandidate {
                path: candidate.result.path.clone(),
                base_position: (entry < query_count).then_some(entry),
                entry,
                exact: candidate.result.evidence.tier == EvidenceTier::Exact,
            })
            .collect::<Vec<_>>();
        let mut placements = split_query::query_primary_order(
            &candidates,
            &split.patterns.alternatives,
            &qualified_definitions,
            semantic_absent,
        );
        split_query::apply_placements(
            &mut page.reply.canonical_list,
            &mut placements,
            split.patterns.definition_sites(),
        );
        paging::recut_page(&mut page.reply, page_request);
        Some(placements)
    });
    // Backstop against a stale index (for example a borrowed snapshot that
    // still lists another checkout's files): drop page entries whose file is
    // not on disk. Only the returned page is checked, and nothing is re-ranked
    // or refilled, so the order of present files and the offsets of later
    // pages stay the same. The count is reported with the results.
    let presence = crate::search_index::take_present_on_disk(
        std::mem::take(&mut page.reply.page),
        usize::MAX,
        |entry| entry.result.path.as_path(),
        "aft_search",
    );
    page.reply.page = presence.present;
    let missing_on_disk = presence.dropped;
    let confidence = ConfidenceEngine::running()
        .evaluate_reply(&page.reply)
        .map_err(|error| error.to_string())?;
    let mut recall_audit = audit_enabled.then(|| {
        recall_audit::engine_audit(recall_audit::EngineAuditInput {
            project_root,
            plan,
            index: text_index,
            query_trigrams: &query_trigrams,
            candidate_filter: &candidate_filter,
            lexical_order: lexical_candidates
                .iter()
                .map(|candidate| candidate.path.clone())
                .collect(),
            lexical_pool_size: lexical.selected_pool_size(),
            exact_candidates: &exact_candidates,
            semantic_chunks: audit_semantic_chunks,
            path_lookup_candidates: &path_lookup_candidates,
            canonical_list: &page.reply.canonical_list,
            page_len: page.reply.page.len(),
            retrieval_depth: page.reply.retrieval_depth,
            lanes_exhausted: page.reply.lanes_exhausted,
        })
    });
    if let Some(audit) = recall_audit.as_mut() {
        let mut metadata = semantic_metadata.iter().collect::<Vec<_>>();
        metadata.sort_by_key(|(path, _)| *path);
        let mut symbols = semantic_symbol_previews.iter().collect::<Vec<_>>();
        symbols.sort_by_key(|(path, _)| *path);
        // Display paths hide canonical prefixes and aliases. Keep Debug forms
        // of the actual lookup keys and page paths so a missing preview can be
        // distinguished from a file-summary winner without changing ranking.
        audit["semantic_preview"] = serde_json::json!({
            "metadata": metadata.iter().map(|(path, preview)| serde_json::json!({
                "path_debug": format!("{path:?}"),
                "name": preview.name,
                "kind": symbol_kind_label(&preview.kind),
                "score": preview.semantic_score,
            })).collect::<Vec<_>>(),
            "symbol_metadata": symbols.iter().map(|(path, preview)| serde_json::json!({
                "path_debug": format!("{path:?}"),
                "name": preview.name,
                "kind": symbol_kind_label(&preview.kind),
                "score": preview.semantic_score,
            })).collect::<Vec<_>>(),
            "ranked_page": page.reply.page.iter().map(|entry| serde_json::json!({
                "path_debug": format!("{:?}", entry.result.path),
                "tier": entry.result.evidence.tier,
                "best_lane": entry.result.best_lane,
            })).collect::<Vec<_>>(),
        });
    }
    let confidence_telemetry = match confidence.confidence {
        Some(Confidence::High) => Some(ConfidenceTelemetry::High),
        Some(Confidence::Low) => Some(ConfidenceTelemetry::Low),
        None => None,
    };
    let provenance =
        ObservedProvenance::from_reply(&page.reply).map_err(|error| error.to_string())?;
    let structured = TelemetryAssembler::new(&page, provenance)
        .assemble(TelemetryRun {
            shape: plan.shape,
            confidence: confidence_telemetry,
            variants: plan.variants.clone(),
            embedding_calls: crate::search_b2::embed_counter::read(request_id).requested as usize,
            snapshot_generation: generation,
        })
        .map_err(|error| error.to_string())?;
    let mut structured_content =
        serde_json::to_value(structured).map_err(|error| error.to_string())?;
    if let Some(plan_object) = structured_content
        .get_mut("plan")
        .and_then(serde_json::Value::as_object_mut)
    {
        plan_object.insert(
            "callback_counts".to_string(),
            serde_json::Value::Object(
                callback_counts
                    .into_iter()
                    .map(|(lane, count)| (lane.as_str().to_string(), serde_json::json!(count)))
                    .collect(),
            ),
        );
    }
    // The trailer (the "shown N of M" line) reports how complete the list is.
    // A query-only request reports its own bounds through its disclosures. A
    // split request's pattern examination may stop at a file or time bound
    // before every candidate file is read; files never read can still match,
    // so the list is then only a lower bound, however much of it the page shows.
    let trailer = SearchTrailer::from_page(&page, ExactPassState::Complete)
        .map_err(|error| error.to_string())?;
    let results_list_envelope = match split {
        Some(split) if split.patterns.examination.capped => trailer.bounded_input_projection(),
        _ if identifier_exact_capped && page.stop_state == paging::StopState::S2Exhausted => {
            trailer.bounded_input_projection()
        }
        _ => trailer.shared_envelope_projection(),
    };

    drop(fusion_cost);
    let _snippet_cost = telemetry::CostPhase::start("snippet");
    let pattern_sites = split.map(|split| split.patterns.definition_lines());
    let mut results = Vec::with_capacity(page.reply.page.len());
    for entry in &page.reply.page {
        let ranked = &entry.result;
        let declaration_hit = declaration && ranked.evidence.tier == EvidenceTier::Exact;
        let semantic_preview = (!declaration_hit)
            .then(|| take_semantic_preview(&mut semantic_metadata, &ranked.path))
            .flatten();
        let semantic_backed = semantic_preview.is_some();
        let mut result = semantic_preview.unwrap_or_else(|| HybridResult {
            file: ranked.path.clone(),
            name: ranked
                .path
                .file_stem()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_string(),
            kind: SymbolKind::FileSummary,
            start_line: 0,
            end_line: 0,
            exported: false,
            score: 0.0,
            source: "lexical",
            semantic_score: None,
            lexical_score: None,
            hybrid_boosted: false,
            exact: false,
            textual_evidence: false,
            fusion_score: 0.0,
            snippet: String::new(),
        });
        result.textual_evidence = ranked.evidence.tier == EvidenceTier::Exact;
        result.fusion_score = ranked.fusion_score.unwrap_or(1.0);
        result.score = ranked.lane_score.unwrap_or(result.fusion_score);
        result.lexical_score = lexical_scores.get(&ranked.path).copied().or_else(|| {
            entry
                .admitted_contributions
                .iter()
                .find(|contribution| contribution.lane == SearchLaneKind::Lexical)
                .map(|contribution| contribution.raw_score)
        });
        result.hybrid_boosted = semantic_backed && result.lexical_score.is_some();
        result.source = match ranked.evidence.tier {
            EvidenceTier::Exact if semantic_backed => "semantic",
            EvidenceTier::Exact => match ranked.evidence.kind {
                EvidenceKind::Anchored => "anchored",
                _ => "exact",
            },
            EvidenceTier::NonExact => match ranked.best_lane {
                Some(SearchLaneKind::Semantic) => "semantic",
                // A pattern match is textual evidence like a lexical hit, and
                // is rendered the same way: the file with its matching line.
                Some(SearchLaneKind::Lexical)
                | Some(SearchLaneKind::PatternDefinition)
                | Some(SearchLaneKind::PatternMention) => "lexical",
                _ => "hybrid",
            },
        };
        let pattern_file = split.and_then(|split| split.patterns.file(&ranked.path));
        if pattern_file
            .is_some_and(|file| file.show_matching_symbol(ctx, pattern_sites.as_ref(), &mut result))
        {
            result.exact = exact_lane::public_exact(&result, public_query, plan.shape);
            results.push(result);
            continue;
        }
        // A textual winner backed by a semantic summary can still have a
        // useful lower-scoring symbol preview.
        if !declaration_hit
            && matches!(result.kind, SymbolKind::FileSummary)
            && (result.textual_evidence || result.source == "lexical")
        {
            if let Some(symbol) = take_semantic_preview(&mut semantic_symbol_previews, &ranked.path)
            {
                result.name = symbol.name;
                result.kind = symbol.kind;
                result.start_line = symbol.start_line;
                result.end_line = symbol.end_line;
                result.exported = symbol.exported;
                result.snippet = symbol.snippet;
            }
        }
        if let Some(pattern_file) = pattern_file
            .filter(|_| matches!(result.kind, SymbolKind::FileSummary) && !result.textual_evidence)
        {
            let leading = pattern_file.leading_line();
            let anchor = leading.line_text.find(&leading.match_text).unwrap_or(0);
            result.start_line = leading.line.saturating_sub(1);
            result.end_line = result.start_line;
            result.snippet = snippet_bounds::window_snippet_line(&leading.line_text, anchor);
        } else if matches!(result.kind, SymbolKind::FileSummary)
            && (result.textual_evidence || result.source == "lexical")
        {
            let match_query = if result.textual_evidence {
                exact_input
            } else {
                query
            };
            let definition_line = (ranked.evidence.kind == EvidenceKind::Definition)
                .then_some(ranked.symbol_range)
                .flatten()
                .and_then(|range| definition_line_from_source(&ranked.path, range));
            if let Some((line, text)) = definition_line.or_else(|| {
                if declaration_hit {
                    exact_lane::declaration_literal_line(&ranked.path, match_query)
                } else {
                    matching_line_from_source(&ranked.path, match_query, ranked.symbol_range)
                }
            }) {
                result.start_line = line;
                result.end_line = line;
                result.snippet = text;
            }
        }
        result.exact = exact_lane::public_exact(&result, public_query, plan.shape);
        results.push(result);
    }

    let page_end = page_request.offset().saturating_add(page_request.top_k());
    let prose_found = split.map(|_| query_paths);
    if let Some(answer) = &not_found {
        // The answer replaces the fuzzy ranking: its results are the nearest
        // names, paged like any list so every page size agrees.
        let results = answer
            .names
            .iter()
            .skip(page_request.offset())
            .take(page_request.top_k())
            .map(|name| HybridResult {
                file: name.path.clone(),
                name: name.name.clone(),
                kind: SymbolKind::FileSummary,
                start_line: name.line,
                end_line: name.line,
                exported: false,
                score: 0.0,
                source: NEAREST_NAME_SOURCE,
                semantic_score: None,
                lexical_score: None,
                hybrid_boosted: false,
                exact: false,
                textual_evidence: false,
                fusion_score: 0.0,
                snippet: name.line_text.clone(),
            })
            .collect::<Vec<_>>();
        let results_list_envelope = crate::list_envelope::ListEnvelope::new(
            results.len(),
            crate::list_envelope::Total::Exact(answer.names.len()),
            crate::list_surfaces::search::SEARCH_UNIT,
            Vec::new(),
            crate::list_surfaces::search::SEARCH_NARROW,
        );
        return Ok(EngineRanking {
            results,
            excluded_test_name_match: excluded_test_name_match.get(),
            more_available: false,
            engine_capped: false,
            results_list_envelope,
            confidence_line: None,
            structured_content,
            recall_audit,
            missing_on_disk: 0,
            anchored_admission: (0, 0),
            exact_disclosures,
            index_disclosures,
            exact_match_files,
            rerank_note: None,
            prose_found,
            split_placements,
            not_found: not_found.clone(),
            literal_absent: None,
        });
    }
    Ok(EngineRanking {
        results,
        excluded_test_name_match: excluded_test_name_match.get(),
        // Lane exhaustion describes the materialized page, not the separately
        // bounded identifier fallback. A cap cannot certify no further results.
        more_available: identifier_exact_capped
            || page_end < page.reply.canonical_list.len()
            || !matches!(page.stop_state, paging::StopState::S2Exhausted),
        engine_capped: identifier_exact_capped
            || matches!(page.stop_state, paging::StopState::S3DepthCap),
        results_list_envelope,
        confidence_line: confidence.flat_head_line,
        structured_content,
        recall_audit,
        missing_on_disk,
        anchored_admission,
        exact_disclosures,
        index_disclosures,
        exact_match_files,
        rerank_note,
        prose_found,
        split_placements,
        not_found: None,
        literal_absent,
    })
}

fn handle_engine_only_search(
    req: &RawRequest,
    ctx: &AppContext,
    params: &SemanticSearchParams,
    shape: &QueryShape,
    semantic_status: &'static str,
    semantic_snapshot: &SemanticIndexStatus,
    mut warnings: Vec<String>,
    project_root: &Path,
    page_request: paging::ValidatedPageRequest,
    extensions: &dyn extensions::SearchExtensions,
    plan: &extensions::LanePlan<'_>,
) -> Response {
    let mut lexical_plan = plan.clone();
    lexical_plan
        .selected_lanes
        .retain(|lane| *lane != SearchLaneKind::Semantic);
    let mut ranked = match run_engine_ranking(
        &req.id,
        ctx,
        project_root,
        &params.query,
        public_query(req),
        params.include_tests,
        Vec::new(),
        page_request,
        extensions,
        &lexical_plan,
        None,
        None,
    ) {
        Ok(ranked) => ranked,
        Err(error) => return Response::error(&req.id, "search_engine_failed", error),
    };
    // Worded after ranking: a borrowed-index notice names how many files the
    // exact pass matched.
    let lane_state = semantic_lane_state(
        ctx,
        semantic_status,
        semantic_snapshot,
        ranked.exact_match_files,
    );
    let semantic_status = lane_state.semantic_status;
    if !matches!(semantic_status, "ready" | meaning_off::STATUS) {
        warnings.push("Semantic search unavailable; using lexical-only fallback.".to_string());
    }
    let enrich_cost = telemetry::CostPhase::start("enrich");
    let snippets_incomplete =
        enrich_snippets_from_source_with_context(&mut ranked.results, project_root, Some(ctx));
    drop(enrich_cost);
    let format_cost = telemetry::CostPhase::start("format");
    let (mut text, rendered_results) = format_ranked_text_counted(
        &ranked.results,
        project_root,
        ranked.more_available,
        snippets_incomplete,
        Some(ctx),
        ranked.literal_absent.as_deref(),
    );
    drop(format_cost);
    if let Some(answer) = &ranked.not_found {
        entry::capture::discard_snippets();
        text = answer.render(project_root);
    }
    // Every reply served without the semantic lane says why, so a reader never
    // mistakes a lexical-only ranking for a semantic one.
    if let Some(line) = lane_state.opening_line() {
        text = format!("{line}\n\n{text}");
    }
    if let Some(line) = ranked.confidence_line {
        text.push_str("\n\n");
        text.push_str(line);
    }
    let mut extras = serde_json::Map::new();
    crate::list_surfaces::search::attach_projected_search_envelope(
        &mut extras,
        &ranked.results_list_envelope,
    );
    extras.insert("structuredContent".to_string(), ranked.structured_content);
    extras.insert(
        "rendered_results".to_string(),
        serde_json::json!(rendered_results),
    );
    if let Some(mut audit) = ranked.recall_audit {
        // This route runs no semantic lane. The audit still reports where
        // semantic retrieval would have ranked the targets, which is the
        // question a routing change has to answer before it is made.
        let full_ranking = if semantic_status == "ready" {
            match data_meaning_for(ctx, plan) {
                Some(Some(meaning)) => {
                    embed_query_for_data(&params.query, ctx, &meaning).and_then(|vector| {
                        recall_audit_full_semantic_from(
                            crate::commands::data_search::MeaningIndex::Data(&meaning),
                            project_root,
                            params.include_tests,
                            &vector,
                        )
                    })
                }
                Some(None) => Err("semantic index not_ready".to_string()),
                None => embed_query(&params.query, ctx).and_then(|vector| {
                    recall_audit_full_semantic(ctx, project_root, params.include_tests, &vector)
                }),
            }
        } else {
            Err(format!("semantic index {semantic_status}"))
        };
        recall_audit::attach_semantic_coverage(&mut audit, project_root, full_ranking, false);
        extras.insert("recall_audit".to_string(), audit);
    }
    extras.insert(
        "lexical_only_fallback".to_string(),
        serde_json::json!(semantic_status != "ready"),
    );
    extras.insert(
        "semantic_unavailable".to_string(),
        serde_json::json!(semantic_status != "ready"),
    );
    extras.insert(
        "lexical_engine_capped".to_string(),
        serde_json::json!(ranked.engine_capped),
    );
    if let Some(note) = lane_state.note() {
        extras.insert("note".to_string(), serde_json::json!(note));
    }
    disclose_missing_on_disk(ranked.missing_on_disk, &mut text, &mut extras);
    disclose_rerank_note(&ranked.rerank_note, &mut text);
    disclose_anchored_admission(ranked.anchored_admission, &mut text, &mut extras);
    disclose_excluded_test_match(ranked.excluded_test_name_match, &mut text);
    disclose_exact_gaps(&ranked.exact_disclosures, &mut text, &mut extras);
    disclose_index_gaps(&ranked.index_disclosures, &mut text, &mut extras);
    search_response(
        req,
        SearchResponseParts {
            query: &params.query,
            interpreted_as: if semantic_status == "ready" {
                "engine"
            } else {
                "lexical"
            },
            query_kind: query_kind_label(shape.kind),
            semantic_status,
            status: if semantic_status == "building" {
                "building"
            } else {
                "ready"
            },
            complete: matches!(semantic_status, "ready" | meaning_off::STATUS),
            text,
            results: ranked.results.iter().map(result_to_json).collect(),
            more_available: ranked.more_available,
            engine_capped: ranked.engine_capped,
            fully_degraded: false,
            warnings,
            extras,
        },
    )
}

fn handle_semantic_or_hybrid_search(
    req: &RawRequest,
    ctx: &AppContext,
    params: SemanticSearchParams,
    top_k: usize,
    shape: QueryShape,
    mode: SearchMode,
    lexical_ready: bool,
    status: SemanticIndexStatus,
    semantic_status: &'static str,
    mut warnings: Vec<String>,
    project_root: &Path,
    page_request: paging::ValidatedPageRequest,
    extensions: &dyn extensions::SearchExtensions,
    engine_plan: &extensions::LanePlan<'_>,
) -> Response {
    // A ready index can still be missing a large batch of files whose vectors
    // are masked while they re-embed. Replies then say `refreshing` and mark
    // the semantic lane partial instead of presenting it as complete.
    let mass_refresh_pending = status.mass_refresh_pending();
    match &status {
        SemanticIndexStatus::Disabled
        | SemanticIndexStatus::Off(_)
        | SemanticIndexStatus::Failed(_) => {
            let gap = semantic_status_gap(&status)
                .expect("a disabled, off or failed semantic index always has a gap");
            return semantic_unavailable_or_fallback_response(
                req,
                ctx,
                &params,
                mode,
                &shape,
                gap.semantic_status,
                gap.status,
                gap.detail,
                gap.footer_reason.as_ref(),
                false,
                warnings,
                project_root,
                top_k,
                page_request,
                extensions,
                engine_plan,
            );
        }
        SemanticIndexStatus::Building { .. } => {
            ctx.note_index_query(
                crate::logging::IndexPlane::Semantic,
                "semantic_search",
                0,
                "building",
            );
            if mode == SearchMode::Semantic && !lexical_ready {
                return handle_grep_search(
                    req,
                    ctx,
                    &params.query,
                    params.offset,
                    top_k,
                    &shape,
                    SearchMode::Literal,
                    "building",
                    warnings,
                    project_root,
                    params.include_tests,
                    page_request,
                    extensions,
                    engine_plan,
                    None,
                    None,
                    None,
                );
            }

            return handle_engine_only_search(
                req,
                ctx,
                &params,
                &shape,
                "building",
                &status,
                warnings,
                project_root,
                page_request,
                extensions,
                engine_plan,
            );
        }
        SemanticIndexStatus::Ready { refreshing, .. } => {
            if !refreshing.is_empty() {
                warnings.push(format!(
                    "{} file(s) refreshing; results for those files may be temporarily missing",
                    refreshing.len()
                ));
            }
            ctx.note_index_query(
                crate::logging::IndexPlane::Semantic,
                "semantic_search",
                0,
                if refreshing.is_empty() {
                    "ok"
                } else {
                    "partial"
                },
            );
        }
    }
    let semantic_status = if mass_refresh_pending.is_some() {
        "refreshing"
    } else {
        semantic_status
    };

    // With views enabled, the root's own checkout view serves the semantic
    // lane; it is `None` for every views-off root.
    // With the data layer on, its meaning plane serves the lane instead of
    // today's index: `Some(None)` when it cannot serve this request.
    let data_meaning = data_meaning_for(ctx, engine_plan);
    let semantic_loaded = match &data_meaning {
        Some(meaning) => meaning.is_some(),
        None => match semantic_index_loaded_with_budget(ctx) {
            Ok(loaded) => loaded,
            Err(()) => {
                return artifact_contention_fallback_response(
                    req,
                    ctx,
                    &params,
                    &shape,
                    project_root,
                    top_k,
                    "semantic index remained busy",
                );
            }
        },
    };
    let data_meaning = data_meaning.flatten();
    if !semantic_loaded {
        let gap = semantic_not_loaded_gap();
        return semantic_unavailable_or_fallback_response(
            req,
            ctx,
            &params,
            mode,
            &shape,
            gap.semantic_status,
            gap.status,
            gap.detail,
            gap.footer_reason.as_ref(),
            false,
            warnings,
            project_root,
            top_k,
            page_request,
            extensions,
            engine_plan,
        );
    }

    let embedded = match &data_meaning {
        Some(meaning) => embed_query_for_data(&params.query, ctx, meaning),
        None => embed_query(&params.query, ctx),
    };
    let query_vector = match embedded {
        Ok(query_vector) => query_vector,
        Err(error) => {
            if search_cancellation_requested() {
                return cancelled_search_response(req);
            }
            let gap = semantic_embed_gap(&error);
            let off = gap.off;
            let reason = query_embedding_failure_reason(&error, gap.footer_reason.as_ref());
            let response = semantic_unavailable_or_fallback_response(
                req,
                ctx,
                &params,
                mode,
                &shape,
                gap.semantic_status,
                gap.status,
                gap.detail,
                gap.footer_reason.as_ref(),
                true,
                warnings,
                project_root,
                top_k,
                page_request,
                extensions,
                engine_plan,
            );
            return with_semantic_query_failure(response, reason, off);
        }
    };
    if search_cancellation_requested() {
        return cancelled_search_response(req);
    }

    // Candidate enumeration is fixed across page sizes so every requested
    // interval is cut from the same ranked tuple.
    let semantic_limit = SEMANTIC_ENUMERATION_LIMIT;
    let semantic_fetch_limit = semantic_limit.saturating_add(1);
    let candidates = folder_scope::candidates(project_root, params.include_tests);
    let mut semantic_gaps = None;
    let mut semantic_results = if let Some(meaning) = data_meaning.as_deref() {
        meaning.note_read(&req.id);
        let (results, gaps) =
            data_meaning_search(meaning, &query_vector, semantic_fetch_limit, &candidates);
        semantic_gaps = gaps;
        results
    } else {
        match try_read_with_budget(ctx.semantic_index(), INTERACTIVE_ARTIFACT_READ_BUDGET) {
            Some(semantic_index) => semantic_index
                .as_ref()
                .map(|index| {
                    waits::timed(waits::SearchWait::VectorSearch, || {
                        index.search_filtered(&query_vector, semantic_fetch_limit, &candidates)
                    })
                })
                .unwrap_or_default(),
            None => {
                let gap = semantic_artifacts_busy_gap();
                let reason = gap.footer_reason.to_string();
                let response = semantic_unavailable_or_fallback_response(
                    req,
                    ctx,
                    &params,
                    mode,
                    &shape,
                    gap.semantic_status,
                    gap.status,
                    gap.detail,
                    gap.footer_reason.as_ref(),
                    true,
                    warnings,
                    project_root,
                    top_k,
                    page_request,
                    extensions,
                    engine_plan,
                );
                return with_semantic_query_failure(response, reason, None);
            }
        }
    };
    let semantic_status = semantic_gaps
        .as_ref()
        .map_or(semantic_status, CheckoutSemanticGaps::status);
    if ctx.shared_artifacts_read_only() {
        semantic_results.retain(|result| result.file.is_file());
    }
    let semantic_more_available = semantic_results.len() > semantic_limit;
    if semantic_more_available {
        semantic_results.truncate(semantic_limit);
    }
    let mut engine_ranking = match run_engine_ranking(
        &req.id,
        ctx,
        project_root,
        &params.query,
        public_query(req),
        params.include_tests,
        semantic_results,
        page_request,
        extensions,
        engine_plan,
        None,
        None,
    ) {
        Ok(ranking) => ranking,
        Err(error) => return Response::error(&req.id, "search_engine_failed", error),
    };
    if ctx.shared_artifacts_read_only() {
        engine_ranking
            .results
            .retain(|result| result.file.is_file());
    }
    let more_available = engine_ranking.more_available || semantic_more_available;
    if let Some(audit) = engine_ranking.recall_audit.as_mut() {
        let full_ranking = match data_meaning.as_deref() {
            Some(meaning) => recall_audit_full_semantic_from(
                crate::commands::data_search::MeaningIndex::Data(meaning),
                project_root,
                params.include_tests,
                &query_vector,
            ),
            None => {
                recall_audit_full_semantic(ctx, project_root, params.include_tests, &query_vector)
            }
        };
        recall_audit::attach_semantic_coverage(audit, project_root, full_ranking, true);
    }
    let mut results = engine_ranking.results;

    if mode == SearchMode::Semantic
        && shape.kind == QueryKind::NaturalLanguage
        && results.is_empty()
        && lexical_ready
    {
        return zero_result_escalation_response(
            req,
            ctx,
            &params.query,
            &shape,
            mode,
            semantic_status,
            warnings,
            params.include_tests,
            project_root,
            project_root,
            semantic_gaps.as_ref(),
            page_request,
            extensions,
            engine_plan,
            None,
        );
    }

    // No score threshold: silent filtering produced "0 results" even when the
    // model had reasonable matches the agent could have judged. Surface every
    // hit so the caller can decide.

    // Read display snippets from source on the fly (top 3 only, rank-budgeted)
    // so both the text rendering and the JSON `results` carry fresh, correctly
    // sized previews. Drives the conditional zoom hint.
    let snippets_incomplete =
        enrich_snippets_from_source_with_context(&mut results, project_root, Some(ctx));

    let (mut text, rendered_results) = format_ranked_text_counted(
        &results,
        project_root,
        more_available,
        snippets_incomplete,
        Some(ctx),
        engine_ranking.literal_absent.as_deref(),
    );
    if let Some(answer) = &engine_ranking.not_found {
        entry::capture::discard_snippets();
        text = answer.render(project_root);
    }
    if let Some(line) = engine_ranking.confidence_line {
        text.push_str("\n\n");
        text.push_str(line);
    }
    let mut extras = serde_json::Map::new();
    crate::list_surfaces::search::attach_projected_search_envelope(
        &mut extras,
        &engine_ranking.results_list_envelope,
    );
    extras.insert(
        "structuredContent".to_string(),
        engine_ranking.structured_content,
    );
    extras.insert(
        "rendered_results".to_string(),
        serde_json::json!(rendered_results),
    );
    if let Some(audit) = engine_ranking.recall_audit {
        extras.insert("recall_audit".to_string(), audit);
    }
    if let Some(pending) = mass_refresh_pending {
        let disclosure = semantic_mass_refresh_disclosure(pending);
        text = format!("{disclosure}\n\n{text}");
        extras.insert("note".to_string(), serde_json::json!(disclosure));
    }
    disclose_missing_on_disk(engine_ranking.missing_on_disk, &mut text, &mut extras);
    disclose_rerank_note(&engine_ranking.rerank_note, &mut text);
    disclose_anchored_admission(engine_ranking.anchored_admission, &mut text, &mut extras);
    disclose_excluded_test_match(engine_ranking.excluded_test_name_match, &mut text);
    disclose_exact_gaps(&engine_ranking.exact_disclosures, &mut text, &mut extras);
    disclose_index_gaps(&engine_ranking.index_disclosures, &mut text, &mut extras);
    let gaps_unrelated = semantic_gaps
        .as_ref()
        .is_some_and(|gaps| gaps.disclose(ctx, req, &results, &mut text, &mut extras));

    let mut response = search_response(
        req,
        SearchResponseParts {
            query: &params.query,
            interpreted_as: interpreted_as_label(mode),
            query_kind: query_kind_label(shape.kind),
            semantic_status,
            status: if mass_refresh_pending.is_some() || semantic_gaps.is_some() {
                "partial"
            } else {
                "ready"
            },
            complete: mass_refresh_pending.is_none() && semantic_gaps.is_none(),
            text,
            results: results.iter().map(result_to_json).collect::<Vec<_>>(),
            more_available,
            engine_capped: engine_ranking.engine_capped,
            fully_degraded: false,
            warnings,
            extras,
        },
    );
    response.notices.search_gaps_unrelated = gaps_unrelated && mass_refresh_pending.is_none();
    response
}

struct SearchResponseParts<'a> {
    query: &'a str,
    interpreted_as: &'static str,
    query_kind: &'static str,
    semantic_status: &'static str,
    status: &'static str,
    complete: bool,
    text: String,
    results: Vec<serde_json::Value>,
    more_available: bool,
    engine_capped: bool,
    fully_degraded: bool,
    warnings: Vec<String>,
    extras: serde_json::Map<String, serde_json::Value>,
}

impl<'a> SearchResponseParts<'a> {
    fn result_count(&self) -> usize {
        self.results.len()
    }
}

fn zero_result_escalation_disclosure(mode: SearchMode) -> &'static str {
    match mode {
        SearchMode::Regex => "[interpreted_as: regex; no exact match — ranked by terms instead]",
        SearchMode::Literal => {
            "[interpreted_as: literal; no exact match — ranked by terms instead]"
        }
        SearchMode::Semantic => {
            "[interpreted_as: semantic; no result above cutoff — ranked by terms instead]"
        }
        SearchMode::Hybrid => {
            "[interpreted_as: hybrid; no result — no further escalation available]"
        }
    }
}

/// Render the single lexical second chance used after an auto-routed lane
/// returns no results. The escalation uses the same exact and lexical engine
/// lanes as an ordinary natural-language request.
fn zero_result_escalation_response(
    req: &RawRequest,
    ctx: &AppContext,
    query: &str,
    shape: &QueryShape,
    mode: SearchMode,
    semantic_status: &'static str,
    mut warnings: Vec<String>,
    include_tests: bool,
    project_root: &Path,
    display_root: &Path,
    semantic_gaps: Option<&CheckoutSemanticGaps>,
    page_request: paging::ValidatedPageRequest,
    extensions: &dyn extensions::SearchExtensions,
    base_plan: &extensions::LanePlan<'_>,
    borrowed_index: Option<(&SearchIndex, &GenerationToken)>,
) -> Response {
    use extensions::RawQuery;

    let (_, facts) = extensions.classify(&RawQuery::new(query));
    let mut escalation_plan =
        extensions.plan(&SearchShape::NaturalLanguage, &facts, &base_plan.readiness);
    escalation_plan
        .selected_lanes
        .retain(|lane| !matches!(*lane, SearchLaneKind::Semantic | SearchLaneKind::Exact));
    let mut ranked = match run_engine_ranking(
        &req.id,
        ctx,
        project_root,
        query,
        public_query(req),
        include_tests,
        Vec::new(),
        page_request,
        extensions,
        &escalation_plan,
        borrowed_index,
        None,
    ) {
        Ok(ranked) => ranked,
        Err(error) => return Response::error(&req.id, "search_engine_failed", error),
    };
    if borrowed_index.is_some() {
        ranked.results.retain(|result| result.file.is_file());
    }
    let snippets_incomplete =
        enrich_snippets_from_source_with_context(&mut ranked.results, project_root, Some(ctx));
    let (mut text, rendered_results) = format_ranked_text_counted(
        &ranked.results,
        display_root,
        ranked.more_available,
        snippets_incomplete,
        Some(ctx),
        ranked.literal_absent.as_deref(),
    );
    if let Some(answer) = &ranked.not_found {
        entry::capture::discard_snippets();
        text = answer.render(display_root);
    }
    text.push('\n');
    text.push_str(zero_result_escalation_disclosure(mode));
    if let Some(line) = ranked.confidence_line {
        text.push_str("\n\n");
        text.push_str(line);
    }
    let mut extras = serde_json::Map::new();
    crate::list_surfaces::search::attach_projected_search_envelope(
        &mut extras,
        &ranked.results_list_envelope,
    );
    extras.insert(
        "zero_result_escalation".to_string(),
        serde_json::json!(true),
    );
    extras.insert("escalation_target".to_string(), serde_json::json!("hybrid"));
    disclose_missing_on_disk(ranked.missing_on_disk, &mut text, &mut extras);
    disclose_rerank_note(&ranked.rerank_note, &mut text);
    disclose_anchored_admission(ranked.anchored_admission, &mut text, &mut extras);
    disclose_excluded_test_match(ranked.excluded_test_name_match, &mut text);
    disclose_exact_gaps(&ranked.exact_disclosures, &mut text, &mut extras);
    disclose_index_gaps(&ranked.index_disclosures, &mut text, &mut extras);
    // The semantic answer may be empty because some files are not embedded
    // yet; the lexical answer still names them.
    let gaps_unrelated = semantic_gaps.is_some_and(|gaps| {
        let mut note = String::new();
        let unrelated = gaps.disclose(ctx, req, &ranked.results, &mut note, &mut extras);
        let lines = note.lines().filter(|line| !line.is_empty());
        warnings.extend(lines.map(str::to_owned));
        unrelated
    });
    extras.insert("structuredContent".to_string(), ranked.structured_content);
    extras.insert(
        "rendered_results".to_string(),
        serde_json::json!(rendered_results),
    );
    let mut response = search_response(
        req,
        SearchResponseParts {
            query,
            interpreted_as: interpreted_as_label(mode),
            query_kind: query_kind_label(shape.kind),
            semantic_status,
            status: "ready",
            complete: true,
            text,
            results: ranked
                .results
                .iter()
                .map(result_to_json)
                .collect::<Vec<_>>(),
            more_available: ranked.more_available,
            engine_capped: ranked.engine_capped,
            fully_degraded: false,
            warnings,
            extras,
        },
    );
    response.notices.search_gaps_unrelated = gaps_unrelated;
    response
}

fn search_response(req: &RawRequest, mut parts: SearchResponseParts<'_>) -> Response {
    if search_cancellation_requested() {
        return cancelled_search_response(req);
    }
    let result_count = parts.result_count();
    if let Some(shown) = parts
        .extras
        .get("rendered_results")
        .and_then(serde_json::Value::as_u64)
        .map(|shown| shown as usize)
        .filter(|shown| *shown < result_count)
    {
        let key = crate::list_surfaces::search::SEARCH_WIRE_KEY;
        let mut envelope = parts
            .extras
            .get(key)
            .cloned()
            .and_then(|value| serde_json::from_value::<ListEnvelope>(value).ok())
            .unwrap_or_else(|| {
                ListEnvelope::new(
                    result_count,
                    Total::Exact(result_count),
                    Unit::Results,
                    Vec::new(),
                    crate::list_surfaces::search::SEARCH_NARROW,
                )
            });
        envelope.shown = shown;
        envelope.causes.push(Reason::Budget);
        envelope
            .causes
            .sort_by_key(|reason| std::cmp::Reverse(reason.precedence()));
        envelope.causes.dedup();
        envelope.reason = envelope.causes.first().copied();
        envelope.unit = Unit::Results;
        parts.extras.insert(
            key.to_owned(),
            serde_json::to_value(envelope).expect("list envelope"),
        );
    }
    let envelope_supplied = parts
        .extras
        .contains_key(crate::list_surfaces::search::SEARCH_WIRE_KEY);
    let text = if envelope_supplied {
        parts
            .text
            .replace(" More results available; raise topK to see more.", "")
    } else {
        parts.text
    };
    let mut object = serde_json::Map::new();
    object.insert("status".to_string(), serde_json::json!(parts.status));
    object.insert("complete".to_string(), serde_json::json!(parts.complete));
    object.insert("text".to_string(), serde_json::json!(text));
    object.insert("query".to_string(), serde_json::json!(parts.query));
    object.insert(
        "include_tests".to_string(),
        serde_json::json!(req
            .params
            .get("include_tests")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)),
    );
    object.insert(
        "interpreted_as".to_string(),
        serde_json::json!(parts.interpreted_as),
    );
    object.insert(
        "query_kind".to_string(),
        serde_json::json!(parts.query_kind),
    );
    object.insert("result_count".to_string(), serde_json::json!(result_count));
    object.insert(
        "results".to_string(),
        serde_json::Value::Array(parts.results),
    );
    object.insert(
        "more_available".to_string(),
        serde_json::json!(parts.more_available),
    );
    object.insert(
        "engine_capped".to_string(),
        serde_json::json!(parts.engine_capped),
    );
    object.insert(
        "fully_degraded".to_string(),
        serde_json::json!(parts.fully_degraded),
    );
    object.insert(
        "semantic_status".to_string(),
        serde_json::json!(parts.semantic_status),
    );
    if !parts.warnings.is_empty() {
        object.insert("warnings".to_string(), serde_json::json!(parts.warnings));
    }
    for (key, value) in parts.extras {
        object.insert(key, value);
    }
    Response::success(&req.id, serde_json::Value::Object(object))
}

/// Build protocol fixtures with the production ranked renderer and its own
/// admitted-result count, without requiring matching files in a search index.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn ranked_response_for_test(
    req: &RawRequest,
    root: &Path,
    results: Vec<HybridResult>,
) -> Response {
    let (text, shown) = format_ranked_text_counted(&results, root, false, false, None, None);
    let mut extras = serde_json::Map::new();
    extras.insert("rendered_results".into(), serde_json::json!(shown));
    search_response(
        req,
        SearchResponseParts {
            query: req
                .params
                .get("query")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("fixture"),
            interpreted_as: "lexical",
            query_kind: "identifier",
            semantic_status: "ready",
            status: "ready",
            complete: true,
            text,
            results: results.iter().map(result_to_json).collect(),
            more_available: false,
            engine_capped: false,
            fully_degraded: false,
            warnings: Vec::new(),
            extras,
        },
    )
}

fn artifact_contention_fallback_response(
    req: &RawRequest,
    ctx: &AppContext,
    params: &SemanticSearchParams,
    shape: &QueryShape,
    project_root: &Path,
    top_k: usize,
    artifact: &str,
) -> Response {
    semantic_unavailable_grep_fallback_response(
        req,
        ctx,
        params,
        shape,
        "unavailable",
        format!(
            "Search artifacts were busy beyond the {}ms interactive budget ({artifact}).",
            INTERACTIVE_ARTIFACT_READ_BUDGET.as_millis()
        ),
        "artifact contention",
        false,
        false,
        Vec::new(),
        project_root,
        top_k,
    )
}

fn semantic_unavailable_or_fallback_response(
    req: &RawRequest,
    ctx: &AppContext,
    params: &SemanticSearchParams,
    mode: SearchMode,
    shape: &QueryShape,
    semantic_status: &'static str,
    _unavailable_status: &'static str,
    detail: String,
    footer_reason: &str,
    _force_lexical_fallback: bool,
    mut warnings: Vec<String>,
    project_root: &Path,
    top_k: usize,
    page_request: paging::ValidatedPageRequest,
    extensions: &dyn extensions::SearchExtensions,
    engine_plan: &extensions::LanePlan<'_>,
) -> Response {
    #[cfg(any(debug_assertions, feature = "test-timing-hooks"))]
    crate::semantic_index::observe_query_embedding_phase("fallback_start");
    if engine_plan.readiness.lexical_index {
        let mut lexical_plan = engine_plan.clone();
        lexical_plan
            .selected_lanes
            .retain(|lane| *lane != SearchLaneKind::Semantic);
        let mut ranked = match run_engine_ranking(
            &req.id,
            ctx,
            project_root,
            &params.query,
            public_query(req),
            params.include_tests,
            Vec::new(),
            page_request,
            extensions,
            &lexical_plan,
            None,
            None,
        ) {
            Ok(ranked) => ranked,
            Err(error) => return Response::error(&req.id, "search_engine_failed", error),
        };
        let snippets_incomplete =
            enrich_snippets_from_source_with_context(&mut ranked.results, project_root, Some(ctx));
        let (mut text, rendered_results) = format_lexical_unavailable_text_counted(
            &detail,
            &ranked.results,
            project_root,
            footer_reason,
            ranked.literal_absent.as_deref(),
        );
        if let Some(answer) = &ranked.not_found {
            entry::capture::discard_snippets();
            text = answer.render(project_root);
        }
        if snippets_incomplete && !ranked.results.is_empty() {
            text.push_str(&format!(
                "\n\nSome snippets were truncated; use read or {} for full context.",
                aft_base::host_tool_names::reply_tool_name("aft_zoom")
            ));
        }
        if let Some(line) = ranked.confidence_line {
            text.push_str("\n\n");
            text.push_str(line);
        }
        if semantic_status != meaning_off::STATUS {
            warnings.push(
                "Semantic search unavailable; returning lexical-only fallback results.".to_string(),
            );
        }
        let mut extras = semantic_unavailable_extras(true);
        crate::list_surfaces::search::attach_projected_search_envelope(
            &mut extras,
            &ranked.results_list_envelope,
        );
        extras.insert("structuredContent".to_string(), ranked.structured_content);
        extras.insert(
            "rendered_results".to_string(),
            serde_json::json!(rendered_results),
        );
        disclose_missing_on_disk(ranked.missing_on_disk, &mut text, &mut extras);
        disclose_rerank_note(&ranked.rerank_note, &mut text);
        disclose_anchored_admission(ranked.anchored_admission, &mut text, &mut extras);
        disclose_excluded_test_match(ranked.excluded_test_name_match, &mut text);
        disclose_exact_gaps(&ranked.exact_disclosures, &mut text, &mut extras);
        disclose_index_gaps(&ranked.index_disclosures, &mut text, &mut extras);

        return search_response(
            req,
            SearchResponseParts {
                query: &params.query,
                interpreted_as: fallback_executed_label(mode, true),
                query_kind: query_kind_label(shape.kind),
                semantic_status,
                status: "ready",
                complete: semantic_status == meaning_off::STATUS,
                text,
                results: ranked.results.iter().map(result_to_json).collect(),
                more_available: ranked.more_available,
                engine_capped: ranked.engine_capped,
                fully_degraded: false,
                warnings,
                extras,
            },
        );
    }

    semantic_unavailable_grep_fallback_response(
        req,
        ctx,
        params,
        shape,
        semantic_status,
        detail,
        footer_reason,
        false,
        trigram_index_still_loading(&engine_plan.readiness),
        warnings,
        project_root,
        top_k,
    )
}

/// Whether the plan was made while the trigram index was still loading, so a
/// lexical answer for it comes from a bounded file walk instead of the index.
fn trigram_index_still_loading(readiness: &extensions::Readiness<'_>) -> bool {
    !readiness.lexical_index
        && readiness
            .reasons
            .iter()
            .any(|reason| reason.starts_with("trigram:building"))
}

fn semantic_unavailable_extras(
    lexical_only_fallback: bool,
) -> serde_json::Map<String, serde_json::Value> {
    let mut extras = serde_json::Map::new();
    extras.insert("semantic_unavailable".to_string(), serde_json::json!(true));
    extras.insert(
        "lexical_only_fallback".to_string(),
        serde_json::json!(lexical_only_fallback),
    );
    extras
}

fn semantic_unavailable_grep_fallback_response(
    req: &RawRequest,
    ctx: &AppContext,
    params: &SemanticSearchParams,
    shape: &QueryShape,
    semantic_status: &'static str,
    detail: String,
    footer_reason: &str,
    borrowed_loading: bool,
    trigram_loading: bool,
    mut warnings: Vec<String>,
    project_root: &Path,
    top_k: usize,
) -> Response {
    let fallback = match execute_degraded_grep_fallback(
        &params.query,
        project_root,
        top_k,
        params.include_tests,
        &req.id,
    ) {
        Ok(result) => result,
        Err(response) => return response,
    };
    let result = &fallback.grep;
    let detail = if borrowed_loading && !result.matches.is_empty() {
        format!(
            "{BORROWED_SEMANTIC_LOADING}; results below are literal matches for the query from a bounded file scan."
        )
    } else {
        detail
    };
    if result.fully_degraded {
        warnings.push(degraded_warning(ctx));
    }
    let mut walk_cut_warnings = Vec::new();
    if fallback.file_cap_reached {
        walk_cut_warnings.push(format!(
            "Degraded grep reached its {}-file scan cap; additional files were not scanned.",
            fallback.file_limit
        ));
    }
    if fallback.walk_budget_reached {
        walk_cut_warnings.push(
            "Degraded grep reached its 10-second walk budget; additional files were not scanned."
                .to_string(),
        );
    }
    warnings.extend(walk_cut_warnings.iter().cloned());
    if semantic_status != meaning_off::STATUS {
        warnings.push(
            "Semantic search unavailable; returning lexical-only fallback results.".to_string(),
        );
    }

    let result_values = result
        .matches
        .iter()
        .map(|grep_match| grep_match_to_json(grep_match, "literal"))
        .collect::<Vec<_>>();
    let more_available = result.truncated
        || result.total_matches > result.matches.len()
        || fallback.file_cap_reached
        || fallback.walk_budget_reached
        || result.skipped_foreign_mounts > 0;
    let mut extras = semantic_unavailable_extras(true);
    if fallback.file_cap_reached || fallback.walk_budget_reached {
        extras.insert(
            "degraded_grep_walk_truncated".to_string(),
            serde_json::json!(true),
        );
    }
    if result.skipped_foreign_mounts > 0 {
        extras.insert(
            "degraded_grep_skipped_foreign_mounts".to_string(),
            serde_json::json!(result.skipped_foreign_mounts),
        );
    }
    if fallback.file_cap_reached {
        extras.insert(
            "degraded_grep_file_limit".to_string(),
            serde_json::json!(fallback.file_limit),
        );
        extras.insert(
            "degraded_grep_candidate_files".to_string(),
            serde_json::json!(fallback.candidate_files),
        );
    }

    let envelope = fallback_search_envelope(
        result_values.len(),
        more_available,
        result.engine_capped,
        fallback.file_cap_reached
            || fallback.walk_budget_reached
            || result.skipped_foreign_mounts > 0,
    );
    if let Some(envelope) = envelope {
        crate::list_surfaces::search::attach_projected_search_envelope(&mut extras, &envelope);
    }

    let mut text =
        format_grep_lexical_unavailable_text(&detail, result, project_root, footer_reason);
    if trigram_loading
        && (fallback.file_cap_reached
            || fallback.walk_budget_reached
            || regex_route::walk_hit_limit(result))
    {
        // The trigram index was still loading when the plan was made, so these
        // results come from a capped file walk, not the index. Lead with that,
        // and with any cap the walk hit, so a short list is not read as every
        // match in the project. The lane footer added later also keeps saying
        // the trigram lane was building (see `SearchLaneStatus::attach_labels`).
        let mut lead = TRIGRAM_BUILDING_BOUNDED_WALK_DISCLOSURE.to_string();
        for warning in &walk_cut_warnings {
            lead.push('\n');
            lead.push_str(warning);
        }
        text = format!("{lead}\n\n{text}");
    }

    search_response(
        req,
        SearchResponseParts {
            query: &params.query,
            // This path ran a literal grep scan over the corpus (the results are
            // GrepLine entries), so report "literal" — not the routed
            // semantic/hybrid mode that never executed.
            interpreted_as: "literal",
            query_kind: query_kind_label(shape.kind),
            semantic_status,
            status: if trigram_loading { "partial" } else { "ready" },
            complete: false,
            text,
            results: result_values,
            more_available,
            engine_capped: result.engine_capped,
            fully_degraded: result.fully_degraded,
            warnings,
            extras,
        },
    )
}

fn execute_degraded_grep_fallback(
    query: &str,
    project_root: &Path,
    top_k: usize,
    include_tests: bool,
    request_id: &str,
) -> Result<DegradedGrepFallbackResult, Response> {
    let compiled = match pattern_compile::compile(
        query,
        CompileOpts {
            literal: true,
            ..CompileOpts::default()
        },
    ) {
        CompileResult::Ok(compiled) => compiled,
        CompileResult::InvalidPattern { message, .. } => {
            return Err(Response::error_with_data(
                request_id,
                "invalid_pattern",
                message,
                serde_json::json!({"pattern": query}),
            ));
        }
        CompileResult::UnsupportedSyntax { feature, .. } => {
            return Err(Response::error_with_data(
                request_id,
                "unsupported_pattern",
                format!(
                    "Pattern uses regex syntax not supported by AFT's engine: {feature}. Rewrite without {feature} or use grep for explicit regex control."
                ),
                serde_json::json!({"pattern": query, "feature": feature}),
            ));
        }
    };

    let max_results = top_k.clamp(1, DEGRADED_GREP_RESULT_LIMIT);
    let started = Instant::now();
    let (files, file_cap_reached, walk_budget_reached, skipped_foreign_mounts) =
        waits::timed(waits::SearchWait::Walk, || {
            collect_degraded_grep_files(project_root, include_tests, started)
        });
    if search_cancellation_requested() {
        return Err(cancelled_search_response_from_id(request_id));
    }
    let candidate_files = files.len();
    let mut matches = Vec::new();
    let mut total_matches = 0usize;
    let mut files_searched = 0usize;
    let mut files_with_matches = 0usize;
    let mut truncated = false;
    let mut engine_capped = file_cap_reached || walk_budget_reached;

    let read_budget_reached = AtomicBool::new(walk_budget_reached);
    let cancellation = crate::executor::current_job_cancellation();
    let rayon_wait = waits::time(waits::SearchWait::Rayon);
    let alloc_label = crate::alloc_trace::carry();
    let io_budget = crate::bounded_io::capture();
    // One CPU-width batch holds at most concurrency × max_results temporary
    // rows (including each path, line window and full match_text), plus the
    // global max_results rows already kept for the reply. Read buffers are
    // separate and bounded by the per-reader ceiling.
    for batch in files.chunks(rayon::current_num_threads().max(1)) {
        let mut readable_files = batch
            .par_iter()
            .enumerate()
            .filter_map(|(index, file)| {
                let _alloc_label = alloc_label.enter();
                if cancellation
                    .as_ref()
                    .is_some_and(|token| token.cancel_requested_before_commit())
                {
                    return None;
                }
                if started.elapsed() >= DEGRADED_GREP_WALK_BUDGET {
                    read_budget_reached.store(true, Ordering::Relaxed);
                    return None;
                }
                crate::bounded_io::with_budget(io_budget.clone(), || {
                    // Rayon does not inherit executor thread-local state. The
                    // streamed reader must see cancellation after admission too.
                    let _cancellation = cancellation
                        .clone()
                        .map(crate::executor::install_job_cancellation);
                    read_degraded_grep_file(file, &compiled, max_results)
                })
                .map(|outcome| (index, file.clone(), outcome))
            })
            .collect::<Vec<_>>();
        #[cfg(test)]
        record_degraded_retained_rows(
            project_root,
            readable_files
                .iter()
                .map(|(_, _, (rows, _))| rows.len())
                .sum(),
        );
        if search_cancellation_requested() {
            return Err(cancelled_search_response_from_id(request_id));
        }
        // Rayon collection order is not part of the response contract; restore the
        // original walker order before applying the existing result-cap semantics.
        readable_files.sort_by_key(|(index, _, _)| *index);

        for (_, _file, (rows, count)) in readable_files {
            if search_cancellation_requested() {
                return Err(cancelled_search_response_from_id(request_id));
            }
            if truncated {
                engine_capped = true;
                break;
            }

            files_searched += 1;

            let remaining = max_results.saturating_sub(matches.len());
            total_matches += count.min(remaining + 1);
            truncated = count > remaining;
            matches.extend(rows.into_iter().take(remaining));
            if count > 0 {
                files_with_matches += 1;
            }
        }
        if truncated {
            break;
        }
    }
    drop(rayon_wait);

    if truncated {
        engine_capped = true;
    }
    sort_grep_matches_by_mtime_desc(&mut matches, project_root);

    let walk_budget_reached = read_budget_reached.load(Ordering::Relaxed);
    Ok(DegradedGrepFallbackResult {
        grep: GrepResult {
            index_sources_unavailable: false,
            index_read_gaps: Vec::new(),
            matches,
            total_matches,
            files_searched,
            files_with_matches,
            index_status: IndexStatus::Fallback,
            truncated,
            fully_degraded: true,
            engine_capped,
            walk_truncated: walk_budget_reached,
            skipped_foreign_mounts,
            missing_on_disk: 0,
            // The walk's time budget is reported through `walk_truncated` above.
            scan_deadline_reached: false,
            files_read_directly: files_searched,
            walk_bound: walk_budget_reached.then_some(crate::search_index::WalkBound::TimeBudget),
            file_kinds: Default::default(),
        },
        file_cap_reached,
        file_limit: DEGRADED_GREP_FILE_LIMIT,
        candidate_files,
        walk_budget_reached,
    })
}

fn read_degraded_grep_file(
    file: &Path,
    compiled: &pattern_compile::CompiledPattern,
    max_results: usize,
) -> Option<(Vec<GrepMatch>, usize)> {
    use crate::large_read::{LineMatcher, MatchVisit, ScanLines};
    let mut reader = crate::bounded_io::reader(file, None).ok()?;
    let size = reader.size_at_open();
    let line_matcher = match compiled {
        pattern_compile::CompiledPattern::Literal(literal)
            if crate::large_read::literal_is_line_local(&literal.needle) =>
        {
            Some(LineMatcher::Literal {
                needle: &literal.needle,
                case_insensitive_ascii: literal.case_insensitive_ascii,
            })
        }
        pattern_compile::CompiledPattern::Regex { compiled, .. }
            if crate::large_read::regex_is_line_local(compiled) =>
        {
            Some(LineMatcher::Regex(compiled))
        }
        _ => None,
    };
    if !crate::large_read::is_large(size) || line_matcher.is_none() {
        crate::large_read::allow_whole(crate::large_read::Site::DegradedGrep, file, size).ok()?;
        let bytes = reader.append(Vec::new(), size as usize).ok()?;
        if crate::search_index::is_binary_bytes(&bytes) {
            return None;
        }
        let content = std::str::from_utf8(&bytes).ok()?;
        crate::large_read::record_whole(crate::large_read::Site::DegradedGrep, bytes.len());
        let mut matches = Vec::new();
        let mut total = 0;
        search_degraded_grep_file(
            file,
            content,
            compiled,
            max_results,
            &mut total,
            &mut false,
            &mut matches,
        );
        return Some((matches, total));
    }
    let head = reader.chunk(Vec::new(), 1024).ok()?;
    if crate::search_index::is_binary_bytes(&head) {
        return None;
    }
    let mut utf8 = crate::large_read::Utf8Check::default();
    let mut valid = true;
    let mut rows = Vec::new();
    let mut total = 0usize;
    let mut reported_end = 0usize;
    let mut read = 0u64;
    let token = crate::executor::current_job_cancellation();
    let scan = crate::large_read::scan_lines(
        crate::large_read::Site::DegradedGrep,
        file,
        &mut reader,
        size,
        head,
        &line_matcher?,
        true,
        |bytes| {
            read += bytes.len() as u64;
            #[cfg(test)]
            observe_degraded_read_step(file, read);
            valid &= utf8.feed(bytes, |_| {});
            if !valid {
                return Some(crate::large_read::ScanEnd::Stopped);
            }
            token
                .as_ref()
                .filter(|token| token.cancel_requested_before_commit())
                .map(|_| {
                    crate::large_read::ScanEnd::Interrupted(
                        crate::large_read::Interrupted::Cancelled,
                    )
                })
        },
        |lines, start, end| {
            if start < reported_end {
                return MatchVisit::SameLine;
            }
            let (line, column, line_text, next_line_start) = lines.line_details(start);
            reported_end = next_line_start;
            if total <= max_results {
                total += 1;
            }
            if rows.len() < max_results {
                let match_text = lines.match_text(start, end);
                rows.push(GrepMatch::new(file, line, column, line_text, match_text));
            }
            MatchVisit::Recorded { next_line_start }
        },
    );
    crate::large_read::record(crate::large_read::Site::DegradedGrep, size, read);
    let ceiling = scan
        .as_ref()
        .is_err_and(crate::large_read::is_ceiling_error);
    // The ceiling probe can split a UTF-8 sequence on the skipped line. Only
    // earlier complete lines produced rows; they need no EOF validation of
    // the partial skipped line. A real cancellation still discards all rows.
    if !valid
        || matches!(scan, Ok(crate::large_read::ScanEnd::Interrupted(_)))
        || scan
            .as_ref()
            .is_err_and(|error| !crate::large_read::is_ceiling_error(error))
        || (!ceiling && !utf8.finish())
    {
        return None;
    }
    Some((rows, total))
}

#[cfg(test)]
static DEGRADED_ROW_WATCHES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, Arc<AtomicUsize>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

#[cfg(test)]
struct DegradedReadWatch {
    bytes: AtomicUsize,
    paused: AtomicBool,
    owner_paused: AtomicBool,
    owner: std::sync::Mutex<Option<std::thread::ThreadId>>,
    reached: std::sync::mpsc::SyncSender<u64>,
    resume: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    resume_owner: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    worker: std::sync::Mutex<Option<std::thread::ThreadId>>,
}

#[cfg(test)]
static DEGRADED_READ_WATCHES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, Arc<DegradedReadWatch>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

#[cfg(test)]
fn observe_degraded_read_step(path: &Path, read: u64) {
    let watch = DEGRADED_READ_WATCHES.lock().unwrap().get(path).cloned();
    if let Some(watch) = watch {
        let owner = *watch.owner.lock().unwrap();
        if Some(std::thread::current().id()) == owner {
            if read >= test_bridge::STEP_BYTES as u64
                && !watch.owner_paused.swap(true, Ordering::Relaxed)
            {
                watch
                    .resume_owner
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(30))
                    .expect("caller releases the coordinating scan");
            }
            return;
        }
        watch.bytes.store(read as usize, Ordering::Relaxed);
        if read >= test_bridge::STEP_BYTES as u64 && !watch.paused.swap(true, Ordering::Relaxed) {
            *watch.worker.lock().unwrap() = Some(std::thread::current().id());
            watch.reached.send(read).unwrap();
            watch
                .resume
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30))
                .expect("caller releases the paused Rayon scan");
        }
    }
}

#[cfg(test)]
#[test]
fn audit1432_round2_degraded_rayon_scan_observes_caller_cancellation_mid_file() {
    let root = tempfile::tempdir().unwrap();
    let paths = [root.path().join("a.rs"), root.path().join("b.rs")];
    let mut source = b"// foo\n".to_vec();
    source.extend(b"// padding without a match\n".repeat((24 << 20) / 27));
    for path in &paths {
        fs::write(path, &source).unwrap();
    }
    let (reached_tx, reached_rx) = std::sync::mpsc::sync_channel(1);
    let (resume_tx, resume_rx) = std::sync::mpsc::sync_channel(1);
    let (owner_tx, owner_rx) = std::sync::mpsc::sync_channel(1);
    let watch = Arc::new(DegradedReadWatch {
        bytes: AtomicUsize::new(0),
        paused: AtomicBool::new(false),
        owner_paused: AtomicBool::new(false),
        owner: std::sync::Mutex::new(None),
        reached: reached_tx,
        resume: std::sync::Mutex::new(resume_rx),
        resume_owner: std::sync::Mutex::new(owner_rx),
        worker: std::sync::Mutex::new(None),
    });
    for path in &paths {
        DEGRADED_READ_WATCHES
            .lock()
            .unwrap()
            .insert(path.clone(), watch.clone());
    }
    struct Reset(Vec<PathBuf>);
    impl Drop for Reset {
        fn drop(&mut self) {
            for path in &self.0 {
                DEGRADED_READ_WATCHES.lock().unwrap().remove(path);
            }
        }
    }
    let _reset = Reset(paths.to_vec());
    let token = crate::executor::JobCancellation::new();
    let request_token = token.clone();
    let path = root.path().to_path_buf();
    let observer = watch.clone();
    let request = std::thread::spawn(move || {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        pool.install(|| {
            *observer.owner.lock().unwrap() = Some(std::thread::current().id());
            let _token = crate::executor::install_job_cancellation(request_token);
            execute_degraded_grep_fallback("foo", &path, 10, true, "rayon-cancel")
        })
    });
    let paused_at = reached_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the production Rayon worker reached a real file step");
    assert_ne!(
        *watch.worker.lock().unwrap(),
        *watch.owner.lock().unwrap(),
        "the test must cross the caller/worker thread boundary"
    );
    token.request_cancel();
    resume_tx.send(()).unwrap();
    owner_tx.send(()).unwrap();
    let result = request.join().unwrap();
    assert!(
        result.is_err(),
        "the cancelled request must not return rows"
    );
    let read = watch.bytes.load(Ordering::Relaxed);
    assert!(read > 0);
    assert!(
        read <= paused_at as usize + test_bridge::STEP_BYTES,
        "worker read {read} bytes after cancellation at {paused_at}"
    );
    assert!(
        read < source.len(),
        "the scan read to EOF after cancellation"
    );
}

#[cfg(test)]
fn record_degraded_retained_rows(root: &Path, rows: usize) {
    if let Some(peak) = DEGRADED_ROW_WATCHES.lock().unwrap().get(root) {
        peak.fetch_max(rows, Ordering::Relaxed);
    }
}

#[cfg(test)]
fn audit1432_degraded_literal() -> pattern_compile::CompiledPattern {
    let pattern_compile::CompileResult::Ok(compiled) = pattern_compile::compile(
        "foo",
        CompileOpts {
            literal: true,
            ..CompileOpts::default()
        },
    ) else {
        panic!("literal");
    };
    compiled
}

#[cfg(test)]
#[test]
fn audit1432_degraded_utf8_split_at_ceiling_keeps_earlier_complete_rows() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("utf8-split.txt");
    let mut bytes = b"foo\n".to_vec();
    bytes.extend(std::iter::repeat_n(
        b'x',
        crate::large_read::WHOLE_READ_CEILING as usize - 1,
    ));
    bytes.extend_from_slice("€\n".as_bytes());
    fs::write(&file, bytes).unwrap();
    let _scope = crate::bounded_io::enter_disclosure_if_absent();
    let (rows, count) = read_degraded_grep_file(&file, &audit1432_degraded_literal(), 10)
        .expect("complete earlier rows survive the ceiling skip");
    assert_eq!(count, 1);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].line, 1);
    assert_eq!(rows[0].line_text, "foo");
    let mut response = Response::success("utf8-split", serde_json::json!({}));
    crate::bounded_io::disclose_large_read_skips(&mut response);
    assert_eq!(
        response.data["skipped_files"][0]["file"],
        serde_json::json!(file)
    );
}

#[cfg(test)]
#[test]
fn audit1432_degraded_invalid_utf8_is_not_named_as_a_ceiling_skip() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("invalid.txt");
    let mut bytes = b"foo\ninvalid\xff\n".to_vec();
    bytes.extend(std::iter::repeat_n(b'x', 17 << 20));
    fs::write(&file, bytes).unwrap();
    let _scope = crate::bounded_io::enter_disclosure_if_absent();
    assert!(read_degraded_grep_file(&file, &audit1432_degraded_literal(), 10).is_none());
    let mut response = Response::success("invalid-utf8", serde_json::json!({}));
    crate::bounded_io::disclose_large_read_skips(&mut response);
    assert!(response.data.get("skipped_files").is_none(), "{response:?}");
}

#[cfg(test)]
#[test]
fn audit1432_degraded_mid_scan_cancellation_never_returns_partial_rows() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("cancel.txt");
    fs::write(&file, b"foo\n".repeat(1024)).unwrap();
    let token = crate::executor::JobCancellation::new();
    let cancel = token.clone();
    let _installed = crate::executor::install_job_cancellation(token);
    let result = test_bridge::large_read::with_test_steps(64, 0, || {
        test_bridge::large_read::with_step_tap(
            move |_| cancel.request_cancel(),
            || read_degraded_grep_file(&file, &audit1432_degraded_literal(), 10),
        )
    });
    assert!(result.is_none(), "cancelled scan returned rows: {result:?}");
}

#[cfg(test)]
#[test]
fn audit1432_presence_unstamped_growth_streams_without_a_false_skip() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("presence.txt");
    fs::write(&file, b"initial\n").unwrap();
    let files = request_files::install();
    test_bridge::keep_request_file(&files, &file, b"old unstamped\n".to_vec(), None);
    let mut grown = b"x\n".repeat((17 << 20) / 2);
    grown.extend_from_slice(b"needle_at_tail\n");
    let _scope = crate::bounded_io::enter_disclosure_if_absent();
    let answer = presence_check_after_unstamped_stat(
        &file,
        "needle_at_tail",
        Instant::now() + Duration::from_secs(60),
        || fs::write(&file, &grown).unwrap(),
    );
    assert!(
        matches!(answer, PresenceCheck::Read(_, true)),
        "growth must use the stream, not make a ceiling skip"
    );
    let mut response = Response::success("presence-growth", serde_json::json!({}));
    crate::bounded_io::disclose_large_read_skips(&mut response);
    assert!(response.data.get("skipped_files").is_none(), "{response:?}");
}

#[cfg(test)]
#[test]
fn audit1432_degraded_transient_rows_are_bounded_by_concurrency_not_all_files() {
    let root = tempfile::tempdir().unwrap();
    let query = format!("foo{}", "x".repeat(16 * 1024 - 3));
    let modified = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for at in 0..24 {
        let path = root.path().join(format!("file-{at:02}.txt"));
        let content = (1..=3)
            .map(|line| format!("file-{at:02} row-{line:02} {query}\n"))
            .collect::<String>();
        fs::write(&path, content).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(modified))
            .unwrap();
    }
    let (walk_order, file_cap, time_cap, _) =
        collect_degraded_grep_files(root.path(), true, Instant::now());
    assert_eq!(walk_order.len(), 24);
    assert!(!file_cap && !time_cap);
    // The walk is the input order, independent of how Rayon completes reads.
    // Equal mtimes make the final reply sort by path, then line.
    let mut expected = walk_order
        .iter()
        .flat_map(|path| (1..=3).map(move |line| (path.clone(), line)))
        .take(10)
        .collect::<Vec<_>>();
    expected.sort();
    let peak = Arc::new(AtomicUsize::new(0));
    DEGRADED_ROW_WATCHES
        .lock()
        .unwrap()
        .insert(root.path().to_path_buf(), peak.clone());
    struct Reset(PathBuf);
    impl Drop for Reset {
        fn drop(&mut self) {
            DEGRADED_ROW_WATCHES.lock().unwrap().remove(&self.0);
        }
    }
    let _reset = Reset(root.path().to_path_buf());
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    let result = pool
        .install(|| execute_degraded_grep_fallback(&query, root.path(), 10, true, "retained-rows"))
        .unwrap();
    assert!(result.grep.truncated);
    assert_eq!(
        result
            .grep
            .matches
            .iter()
            .map(|row| (row.file.clone(), row.line))
            .collect::<Vec<_>>(),
        expected
    );
    assert!(result
        .grep
        .matches
        .iter()
        .all(|row| row.match_text == query));
    for row in &result.grep.matches {
        let name = row.file.file_stem().unwrap().to_str().unwrap();
        assert!(
            row.line_text
                .starts_with(&format!("{name} row-{:02} ", row.line)),
            "{row:?}"
        );
    }
    let retained = peak.load(Ordering::Relaxed);
    assert!(retained > 0, "the observer must have seen a real batch");
    assert_eq!(retained, 2 * 3, "two workers retain at most the three distinct rows each file contains, not all files' rows");
}

#[cfg(test)]
#[test]
fn stage2_degraded_streamed_rows_match_whole_read() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("degraded.txt");
    let pattern_compile::CompileResult::Ok(compiled) = pattern_compile::compile(
        "foo",
        CompileOpts {
            literal: true,
            ..CompileOpts::default()
        },
    ) else {
        panic!("literal");
    };
    for content in [
        "foo foo\r\nhead\nFoo tail\r\r\nfoo é\n",
        "head\nno match\r\n",
        "foo\r",
    ] {
        fs::write(&path, content).unwrap();
        for cap in [0, 1, 10] {
            let mut rows = Vec::new();
            let mut total = 0;
            search_degraded_grep_file(
                &path, content, &compiled, cap, &mut total, &mut false, &mut rows,
            );
            let streamed = test_bridge::large_read::with_test_steps(3, 0, || {
                read_degraded_grep_file(&path, &compiled, cap)
            });
            assert_eq!(
                streamed,
                Some((rows, total)),
                "cap={cap}, content={content:?}"
            );
        }
    }
    fs::write(&path, b"foo\nlater\xff").unwrap();
    assert!(
        test_bridge::large_read::with_test_steps(3, 0, || read_degraded_grep_file(
            &path, &compiled, 10
        ))
        .is_none()
    );
}

fn collect_degraded_grep_files(
    project_root: &Path,
    include_tests: bool,
    started: Instant,
) -> (Vec<PathBuf>, bool, bool, usize) {
    #[cfg(test)]
    test_bridge::grep_executor::note_fallback_walk_for_test();
    // Keep degraded semantic search on the root filesystem: ReadDir::drop can
    // abort the daemon if a disappearing child mount reports ENXIO.
    let skipped_foreign_mounts = Arc::new(AtomicUsize::new(0));
    let boundary = crate::walk_boundary::DeviceBoundary::for_root(project_root).ok();
    // Skip nested linked worktrees of this repository; the walk root itself is
    // always admitted (depth 0).
    let worktrees = crate::project_content::NestedWorktreeBoundary::for_root(project_root);
    let permission_root = project_root.to_path_buf();
    let filters = folder_scope::filters();
    let fence = crate::context::confinement::capture();
    let mut builder = crate::project_walk::GuardedWalkBuilder::new(project_root);
    builder.as_mut().same_file_system(true).hidden(false);
    let walker = crate::context::apply_project_ignore_rules(
        &mut builder,
        project_root,
        if crate::data_layer::read_fence::active() {
            crate::project_walk::IgnoreFileAccess::Fenced
        } else {
            crate::project_walk::IgnoreFileAccess::Allowed
        },
    )
    .filter_entry({
        let skipped_foreign_mounts = Arc::clone(&skipped_foreign_mounts);
        move |entry| {
            let file_type = entry.file_type();
            if !filters.admits_walk_entry(
                entry.path(),
                file_type.as_ref().is_some_and(std::fs::FileType::is_dir),
            ) {
                return false;
            }
            if entry.depth() > 0
                && file_type.is_some_and(|file_type| file_type.is_dir())
                && matches!(
                    boundary
                        .as_ref()
                        .map(|boundary| boundary.should_descend(entry.path())),
                    Some(Ok(false))
                )
            {
                skipped_foreign_mounts.fetch_add(1, Ordering::Relaxed);
                return false;
            }
            if crate::project_content::is_excluded_with_file_type(entry.path(), file_type.as_ref())
                || crate::project_walk::walk_leaves_out(entry, &worktrees)
                || (entry.depth() > 0 && !fence.admits_walk_entry(entry.path()))
            {
                return false;
            }
            let name = entry.file_name().to_string_lossy();
            if file_type.is_some_and(|file_type| file_type.is_dir()) {
                return !matches!(
                    name.as_ref(),
                    "node_modules"
                        | "target"
                        | "venv"
                        | ".venv"
                        | ".git"
                        | "__pycache__"
                        | ".tox"
                        | "dist"
                        | "build"
                ) && (!cfg!(target_os = "macos")
                    || crate::bounded_io::probe_walk_directory(&permission_root, entry.path())
                        .is_ok());
            }
            !crate::os_metadata::is_os_metadata_file_name(entry.file_name())
        }
    })
    .build();

    let mut files = Vec::new();
    for entry in walker.filter_map(Result::ok) {
        if search_cancellation_requested() {
            return (
                files,
                false,
                true,
                skipped_foreign_mounts.load(Ordering::Relaxed),
            );
        }
        if started.elapsed() >= DEGRADED_GREP_WALK_BUDGET {
            return (
                files,
                false,
                true,
                skipped_foreign_mounts.load(Ordering::Relaxed),
            );
        }
        if !entry
            .file_type()
            .is_some_and(|file_type| file_type.is_file())
        {
            continue;
        }
        let path = entry.into_path();
        if !folder_scope::checksum_allowed(&path)
            || !path_allowed_by_include_tests(&path, project_root, include_tests)
        {
            continue;
        }
        if files.len() >= DEGRADED_GREP_FILE_LIMIT {
            return (
                files,
                true,
                false,
                skipped_foreign_mounts.load(Ordering::Relaxed),
            );
        }
        files.push(path);
    }

    (
        files,
        false,
        false,
        skipped_foreign_mounts.load(Ordering::Relaxed),
    )
}

fn search_degraded_grep_file(
    file: &Path,
    content: &str,
    compiled: &pattern_compile::CompiledPattern,
    max_results: usize,
    total_matches: &mut usize,
    truncated: &mut bool,
    matches: &mut Vec<GrepMatch>,
) -> bool {
    let line_starts = grep_executor::line_starts(content);
    let mut seen_lines = HashSet::new();
    let mut matched_this_file = false;

    match compiled {
        pattern_compile::CompiledPattern::Literal(literal) => {
            let Some(needle) = std::str::from_utf8(&literal.needle).ok() else {
                return false;
            };
            if needle.contains('\n') {
                return false;
            }
            let haystack = if literal.case_insensitive_ascii {
                Cow::Owned(content.to_ascii_lowercase())
            } else {
                Cow::Borrowed(content)
            };

            for (offset, matched) in haystack.match_indices(needle) {
                if search_cancellation_requested() {
                    break;
                }
                let match_text = content[offset..offset + matched.len()].to_string();
                let (counted, should_continue) = record_degraded_grep_match(
                    file,
                    content,
                    &line_starts,
                    &mut seen_lines,
                    offset,
                    match_text,
                    max_results,
                    total_matches,
                    truncated,
                    matches,
                );
                matched_this_file |= counted;
                if !should_continue {
                    break;
                }
            }
        }
        pattern_compile::CompiledPattern::Regex { compiled, .. } => {
            compiled.for_each_line_match(
                content.as_bytes(),
                search_cancellation_requested,
                |offset, end| {
                    let (counted, should_continue) = record_degraded_grep_match(
                        file,
                        content,
                        &line_starts,
                        &mut seen_lines,
                        offset,
                        String::from_utf8_lossy(&content.as_bytes()[offset..end]).into_owned(),
                        max_results,
                        total_matches,
                        truncated,
                        matches,
                    );
                    matched_this_file |= counted;
                    should_continue
                },
            );
        }
    }

    matched_this_file
}

fn record_degraded_grep_match(
    file: &Path,
    content: &str,
    line_starts: &[usize],
    seen_lines: &mut HashSet<u32>,
    offset: usize,
    match_text: String,
    max_results: usize,
    total_matches: &mut usize,
    truncated: &mut bool,
    matches: &mut Vec<GrepMatch>,
) -> (bool, bool) {
    let (line, column, line_text) = grep_executor::line_details(content, line_starts, offset);
    if !seen_lines.insert(line) {
        return (false, true);
    }

    *total_matches += 1;
    if matches.len() >= max_results {
        *truncated = true;
        return (true, false);
    }

    matches.push(GrepMatch::new(file, line, column, line_text, match_text));
    (true, true)
}

fn semantic_index_loaded_with_budget(ctx: &AppContext) -> Result<bool, ()> {
    let semantic_index =
        try_read_with_budget(ctx.semantic_index(), INTERACTIVE_ARTIFACT_READ_BUDGET).ok_or(())?;
    Ok(semantic_index.is_some())
}

/// Ranks every semantic chunk against `query_vector` with no enumeration
/// limit, for the recall audit's per-target semantic coverage. It applies the
/// same test-file filter as the live lane so ranks are comparable with it.
fn recall_audit_full_semantic(
    ctx: &AppContext,
    project_root: &Path,
    include_tests: bool,
    query_vector: &[f32],
) -> Result<Vec<recall_audit::AuditChunk>, String> {
    let guard = try_read_with_budget(ctx.semantic_index(), INTERACTIVE_ARTIFACT_READ_BUDGET)
        .ok_or_else(|| "semantic index remained busy".to_string())?;
    let index = guard
        .as_ref()
        .ok_or_else(|| "semantic index is not loaded".to_string())?;
    recall_audit_full_semantic_from(
        crate::commands::data_search::MeaningIndex::Snapshot(index),
        project_root,
        include_tests,
        query_vector,
    )
}

/// [`recall_audit_full_semantic`] over `index`, whichever source it reads.
fn recall_audit_full_semantic_from(
    index: crate::commands::data_search::MeaningIndex<'_>,
    project_root: &Path,
    include_tests: bool,
    query_vector: &[f32],
) -> Result<Vec<recall_audit::AuditChunk>, String> {
    Ok(index
        .search_filtered(
            query_vector,
            usize::MAX,
            &folder_scope::candidates(project_root, include_tests),
        )
        .map_err(|error| error.to_string())?
        .iter()
        .map(recall_audit::AuditChunk::from_result)
        .collect())
}

/// The data layer's meaning plane this request's semantic lane reads, when
/// the data layer serves the lane: the plane readiness admitted, so ranking
/// and readiness see one generation of its vectors, or, for a plan whose
/// readiness was given rather than sampled, the plane as it stands now.
/// `Some(None)` when the data layer serves the lane but cannot serve this
/// request; `None` when today's index serves it.
fn data_meaning_for(
    ctx: &AppContext,
    plan: &extensions::LanePlan<'_>,
) -> Option<Option<Arc<crate::commands::data_search::DataMeaning>>> {
    let data = crate::commands::data_search::DataSemantic::current(ctx)?;
    Some(
        plan.readiness
            .retained()
            .data_meaning()
            .cloned()
            .or_else(|| data.serving().cloned()),
    )
}

/// The query's embedding for a search of the data layer's meaning plane:
/// as [`embed_query`], checked against the plane's vector length.
fn embed_query_for_data(
    query: &str,
    ctx: &AppContext,
    meaning: &crate::commands::data_search::DataMeaning,
) -> Result<Vec<f32>, String> {
    let _cost = telemetry::CostPhase::start("embedding");
    let dimension = crate::commands::data_search::MeaningIndex::Data(meaning).dimension();
    embed_query_for_dimension(query, ctx, dimension, meaning.synapse_default_pin())
}

fn search_index_ready(ctx: &AppContext) -> bool {
    crate::commands::data_search::DataText::ready(ctx).is_some()
}

fn embed_query(query: &str, ctx: &AppContext) -> Result<Vec<f32>, String> {
    let _cost = telemetry::CostPhase::start("embedding");
    #[cfg(any(debug_assertions, feature = "test-timing-hooks"))]
    crate::semantic_index::observe_query_embedding_phase("embed_query_entry");
    let (index_dimension, pin) = {
        let semantic_index =
            try_read_with_budget(ctx.semantic_index(), INTERACTIVE_ARTIFACT_READ_BUDGET)
                .ok_or_else(|| {
                    format!(
                        "semantic index remained busy beyond {}ms",
                        INTERACTIVE_ARTIFACT_READ_BUDGET.as_millis()
                    )
                })?;
        semantic_index.as_ref().map_or((None, None), |index| {
            (
                crate::commands::data_search::MeaningIndex::Snapshot(index).dimension(),
                index.fingerprint().and_then(|fp| fp.synapse_default_pin()),
            )
        })
    };
    embed_query_for_dimension(query, ctx, index_dimension, pin.as_ref())
}

/// Classified query-embedding failure: the user-facing `detail` line that names
/// the mechanism and the remedy when the configured query budget fired, and a
/// short `footer_reason` token for the `[semantic: ...]` status footer the agent
/// sees. Non-timeout errors keep the current message shape and an `unavailable`
/// footer.
///
/// The timeout case is detected via the stable marker
/// [`crate::semantic_index::query_embedding_timeout_budget`] injects at the one
/// site that knows both the typed reqwest error and the Query budget — never by
/// substring-matching reqwest's rendered text, which varies by backend/locale.
struct ClassifiedEmbedQueryError {
    detail: String,
    footer_reason: std::borrow::Cow<'static, str>,
}

/// Footer reason shown when Synapse refuses the embedding request for a
/// query because it is compiling a new input shape or loading the model
/// (`shape_compiling`, `model_loading`).
const WARMING_UP_FOOTER_REASON: &str = "warming up";

/// The query detail for a model that is still warming up. `ready_in_ms` is
/// how long Synapse said the warm-up still needs, when it said so.
fn warming_up_embedding_detail(ready_in_ms: Option<u64>) -> String {
    match ready_in_ms {
        Some(ms) => {
            let seconds = ms.div_ceil(1_000).max(1);
            let eta = if seconds < 60 {
                format!("{seconds}s")
            } else {
                format!("{} min", seconds.div_ceil(60))
            };
            format!(
                "Semantic search unavailable: the embedding model is warming up (expected ready in about {eta}); using keyword search only."
            )
        }
        None => "Semantic search unavailable: the embedding model is warming up; using keyword search only."
            .to_string(),
    }
}

fn classify_embed_query_error(error: &str) -> ClassifiedEmbedQueryError {
    if let Some(pause) = crate::synapse_embed::LanePause::from_error(error) {
        if pause.cause == crate::synapse_embed::PauseCause::WarmingUp {
            return ClassifiedEmbedQueryError {
                detail: warming_up_embedding_detail(pause.retry_after_ms),
                footer_reason: WARMING_UP_FOOTER_REASON.into(),
            };
        }
        ClassifiedEmbedQueryError {
            detail: embed_refusal::fallback_detail(pause.cause).into(),
            footer_reason: "unavailable".into(),
        }
    } else if let Some(timeout_ms) = query_embedding_timeout_budget(error) {
        let detail = "Meaning search timed out. Use exact search; if meaning search keeps timing out, ask the person to check the search service.".into();
        let footer_reason = format!("query embed timeout ({timeout_ms}ms)").into();
        ClassifiedEmbedQueryError {
            detail,
            footer_reason,
        }
    } else if query_embedding_is_busy(error) {
        let clean = strip_query_embedding_busy_marker(error);
        ClassifiedEmbedQueryError {
            detail: format!(
                "Semantic search unavailable: local query embedder is busy finishing an earlier inference; using lexical search only. {clean}"
            ),
            footer_reason: "query embed busy".into(),
        }
    } else {
        ClassifiedEmbedQueryError {
            detail: format!("Semantic search unavailable: {error}"),
            footer_reason: "unavailable".into(),
        }
    }
}

fn rerank_semantic_candidates(results: &mut Vec<SemanticResult>, shape: &QueryShape, query: &str) {
    let (tokens, allow_case_fold) = semantic_rerank_tokens(query, shape);
    let type_concept = query_shape::is_type_concept_identifier_query(query, shape);
    let apply_definition_priors = shape.kind == QueryKind::NaturalLanguage || type_concept;
    let kind_prior_strength = semantic_kind_prior_strength(shape, apply_definition_priors);

    for result in results.iter_mut() {
        result.rank_score = result.score;
        result.cap_protected = false;
        result.rank_score *= semantic_kind_multiplier(&result.kind, kind_prior_strength);

        if !tokens.is_empty()
            && is_definition_kind(&result.kind)
            && tokens
                .iter()
                .any(|token| token_matches_candidate_name(token, result, allow_case_fold))
        {
            result.rank_score *= EXACT_NAME_DEFINITION_BOOST;
            if result.score >= P2_CAP_PROTECTED_COSINE_FLOOR {
                result.cap_protected = true;
            }
        }
    }

    if apply_definition_priors {
        apply_natural_language_diversity_cap(results);
    }
}

mod kind_priors;
use kind_priors::{semantic_kind_multiplier, SemanticKindPriorStrength};

fn semantic_kind_prior_strength(
    shape: &QueryShape,
    apply_definition_priors: bool,
) -> SemanticKindPriorStrength {
    if apply_definition_priors {
        SemanticKindPriorStrength::NaturalLanguage
    } else if shape.kind == QueryKind::Mixed {
        SemanticKindPriorStrength::Mixed
    } else {
        SemanticKindPriorStrength::Inert
    }
}

fn semantic_rerank_tokens(query: &str, shape: &QueryShape) -> (Vec<String>, bool) {
    match shape.kind {
        QueryKind::Identifier => (query_shape::extract_tokens(query, shape), false),
        QueryKind::Mixed => (query_shape::extract_tokens(query, shape), true),
        QueryKind::NaturalLanguage => (query_shape::extract_explicit_code_tokens(query), true),
        QueryKind::Path | QueryKind::ErrorCode | QueryKind::Regex => (Vec::new(), false),
    }
}

fn is_definition_kind(kind: &SymbolKind) -> bool {
    matches!(
        kind,
        SymbolKind::Function
            | SymbolKind::Class
            | SymbolKind::Method
            | SymbolKind::Struct
            | SymbolKind::Interface
            | SymbolKind::Enum
            | SymbolKind::TypeAlias
    )
}

fn token_matches_candidate_name(
    token: &str,
    result: &SemanticResult,
    allow_case_fold: bool,
) -> bool {
    names_equal(token, &result.name, allow_case_fold)
        || result
            .qualified_name
            .as_deref()
            .is_some_and(|qualified_name| names_equal(token, qualified_name, allow_case_fold))
}

fn names_equal(token: &str, name: &str, allow_case_fold: bool) -> bool {
    token == name || (allow_case_fold && token.eq_ignore_ascii_case(name))
}

fn apply_natural_language_diversity_cap(results: &mut Vec<SemanticResult>) {
    let mut cluster_counts: HashMap<(String, SymbolKind), usize> = HashMap::new();
    results.retain(|result| {
        let key = (
            result
                .qualified_name
                .as_deref()
                .unwrap_or(&result.name)
                .to_string(),
            result.kind.clone(),
        );
        let count = cluster_counts.entry(key).or_insert(0);
        if *count < NATURAL_LANGUAGE_CLUSTER_CAP {
            *count += 1;
            true
        } else {
            false
        }
    });
}

/// The "retry in a few seconds" nudge on an empty lexical fallback assumes the
/// semantic lane comes back on its own. That holds for an index still building
/// or a backend blip; it does not hold when the embedding runtime is not
/// installed, where nothing changes until the reader runs the install the
/// detail already names.
fn retry_nudge_for_unavailable_detail(detail: &str) -> &'static str {
    if crate::semantic_index::is_onnx_runtime_unavailable(detail) {
        ""
    } else {
        " Retry in a few seconds."
    }
}

#[cfg(test)]
fn format_lexical_unavailable_text(
    detail: &str,
    results: &[HybridResult],
    project_root: &Path,
    footer_reason: &str,
    literal_absent: Option<&str>,
) -> String {
    format_lexical_unavailable_text_counted(
        detail,
        results,
        project_root,
        footer_reason,
        literal_absent,
    )
    .0
}

fn format_lexical_unavailable_text_counted(
    detail: &str,
    results: &[HybridResult],
    project_root: &Path,
    footer_reason: &str,
    literal_absent: Option<&str>,
) -> (String, usize) {
    if results.is_empty() {
        if footer_reason == meaning_off::STATUS {
            return (meaning_off::body(None, 0), 0);
        }
        let retry = retry_nudge_for_unavailable_detail(detail);
        return (format!(
            "{detail}\n0 lexical matches; the semantic lane is unavailable ({footer_reason}), so prose-style queries may match only via semantic.{retry} [semantic: {footer_reason}]"
        ), 0);
    }

    // A literal no file contains opens the list with that fact, and the
    // list's files are labelled similar rather than matches.
    let (mut sections, shown) = format_result_sections_counted(
        results,
        project_root,
        None,
        snippet_bounds::SEARCH_MAX_OUTPUT_BYTES,
        if literal_absent.is_some() {
            TextualHits::Similar
        } else {
            TextualHits::Matches
        },
    );
    if let Some(literal) = literal_absent {
        sections = format!("{}\n\n{sections}", absent_literal_line(literal));
    }
    if footer_reason == meaning_off::STATUS {
        return (meaning_off::body(Some(&sections), results.len()), shown);
    }
    (format!(
        "{detail}\nSemantic search unavailable; returning lexical-only fallback results.\n\n{}\n\nFound {} lexical fallback result(s). [semantic: {footer_reason}]",
        sections,
        results.len()
    ), shown)
}

fn format_grep_lexical_unavailable_text(
    detail: &str,
    result: &GrepResult,
    project_root: &Path,
    footer_reason: &str,
) -> String {
    let project_root = result_display_root(project_root);
    if footer_reason == meaning_off::STATUS {
        let sections = (!result.matches.is_empty())
            .then(|| crate::commands::grep::format_grep_text(result, project_root));
        return meaning_off::body(sections.as_deref(), result.matches.len());
    }
    if result.matches.is_empty() {
        let retry = retry_nudge_for_unavailable_detail(detail);
        return format!(
            "{detail}\n0 lexical matches; the semantic lane is unavailable ({footer_reason}), so prose-style queries may match only via semantic.{retry} [semantic: {footer_reason}]"
        );
    }

    format!(
        "{detail}\nSemantic search unavailable; returning lexical-only fallback results.\n\n{}\n\nFound {} lexical fallback result(s). [semantic: {footer_reason}]",
        crate::commands::grep::format_grep_text(result, project_root),
        result.matches.len()
    )
}

/// `Semantic backend unavailable (<url>): <reason>` when the configured
/// embedding backend cannot be reached, or `None` while it is reachable. The
/// wording matches the status surfaces (sidebar, `/aft-status`), which render
/// the same outage as `backend unavailable (<url>): <reason>`, so a user can
/// line the search reply up with what the sidebar shows.
fn semantic_backend_unavailable_disclosure(ctx: &AppContext) -> Option<String> {
    let backend = ctx.semantic_backend_health_snapshot();
    if backend.available {
        return None;
    }
    let url = ctx
        .config()
        .semantic
        .display_base_url()
        .map(str::to_owned)
        .filter(|url| !url.trim().is_empty());
    let mut disclosure = "Semantic backend unavailable".to_string();
    if let Some(url) = url {
        disclosure.push_str(&format!(" ({url})"));
    }
    if let Some(reason) = backend
        .last_error
        .filter(|reason| !reason.trim().is_empty())
    {
        disclosure.push_str(&format!(": {reason}"));
    }
    Some(disclosure)
}

/// Why an `aft_search` reply ran without the semantic lane, in two forms: the
/// line that opens the reply text and the `note` field beside the results.
struct SemanticLaneDisclosure {
    text: String,
    note: String,
}

impl SemanticLaneDisclosure {
    fn new(cause: &str) -> Self {
        Self {
            text: format!("{cause}; lexical fallback results follow."),
            note: format!(
                "{cause}; results are lexical-only fallback results from the trigram index."
            ),
        }
    }
}

/// Response key naming why this request's semantic lane failed although the
/// lane itself stayed loaded, for example a failed query embedding. The lane
/// footer reads it so it never calls that lane ready for this answer.
const SEMANTIC_QUERY_FAILURE_KEY: &str = "semantic_query_failure";

/// Lane footer for a semantic lane that is loaded but failed this query.
const SEMANTIC_UNAVAILABLE_FOR_QUERY: &str = "semantic: unavailable for this query ({reason})";

/// Lane footer for a trigram index that was not used because this answer's
/// results were read from files directly.
const TRIGRAM_READ_FILES_DIRECTLY: &str =
    "trigram: loading (this answer read files directly, no index)";

/// Reason a query embedding failed, for the semantic lane footer.
const QUERY_EMBEDDING_FAILED: &str = "query embedding failed";

/// The footer reason for a failed query embedding: the classified reason
/// when the failure has a specific one (a timeout, a busy or warming-up
/// embedder), otherwise that the embedding failed, with the HTTP status when
/// the embedding client reported one (it words those `request failed (HTTP
/// <code> ...`).
fn query_embedding_failure_reason(error: &str, footer_reason: &str) -> String {
    if footer_reason != "unavailable" {
        return footer_reason.to_string();
    }
    let status = error
        .split_once("request failed (HTTP ")
        .and_then(|(_, rest)| rest.get(..3))
        .filter(|code| code.bytes().all(|byte| byte.is_ascii_digit()));
    match status {
        Some(code) => format!("{QUERY_EMBEDDING_FAILED}: HTTP {code}"),
        None => QUERY_EMBEDDING_FAILED.to_string(),
    }
}

/// Record on a successful fallback reply why its semantic lane failed.
fn with_semantic_query_failure(
    mut response: Response,
    reason: String,
    off: Option<MeaningOff>,
) -> Response {
    if response.success {
        if let Some(data) = response.data.as_object_mut() {
            meaning_off::record(data, off);
            data.insert(
                SEMANTIC_QUERY_FAILURE_KEY.to_string(),
                serde_json::json!(reason),
            );
        }
    }
    response
}

/// How a reply served while the semantic lane is building (or not serving
/// for another transient reason) describes the lane.
struct SemanticLaneState {
    /// The reply's `semantic_status`.
    semantic_status: &'static str,
    /// Set when the configured embedding backend cannot be reached.
    backend_unavailable: Option<String>,
    disclosure: Option<SemanticLaneDisclosure>,
}

impl SemanticLaneState {
    /// The line that opens the reply text, if the lane state needs one.
    fn opening_line(&self) -> Option<String> {
        match (&self.backend_unavailable, &self.disclosure) {
            (Some(backend), _) => Some(format!("{backend}; lexical fallback results follow.")),
            (None, Some(disclosure)) => Some(disclosure.text.clone()),
            (None, None) => None,
        }
    }

    /// The reply's `note` field, if the lane state needs one.
    fn note(&self) -> Option<String> {
        match (&self.backend_unavailable, &self.disclosure) {
            (Some(backend), _) => Some(format!(
                "{backend}; results are lexical-only fallback results from the trigram index."
            )),
            (None, Some(disclosure)) => Some(disclosure.note.clone()),
            (None, None) => None,
        }
    }
}

/// Describe a semantic lane reported as `semantic_status` (with `snapshot`
/// its full status); `exact_match_files` is how many files the request's
/// exact pass matched, which a borrowed-index notice names. A lane that is not serving because its backend cannot be
/// reached must say so; describing it as "rebuilding" asks the reader to wait
/// for a build that cannot make progress until the backend returns. A build
/// that has not reached the backend yet has recorded nothing, so a probe (run
/// off this thread) supplies the answer; until it does, the reply says the
/// backend is being checked.
fn semantic_lane_state(
    ctx: &AppContext,
    semantic_status: &'static str,
    snapshot: &SemanticIndexStatus,
    exact_match_files: usize,
) -> SemanticLaneState {
    if matches!(semantic_status, "ready" | meaning_off::STATUS) {
        return SemanticLaneState {
            semantic_status,
            backend_unavailable: None,
            disclosure: None,
        };
    }
    // An announced Synapse lane pause is a scheduled wait, not an outage: a
    // build or fingerprint probe waiting it out reads exactly like a query
    // embedding refused by the same pause, and no backend probe is started.
    let backend = ctx.semantic_backend_health_snapshot();
    if !backend.available && backend.paused_until_ms.is_some() {
        let detail = trailer::paused_backend_detail(&backend);
        return SemanticLaneState {
            semantic_status: "unavailable",
            backend_unavailable: None,
            disclosure: Some(SemanticLaneDisclosure {
                text: detail.clone(),
                note: detail,
            }),
        };
    }
    let check = crate::semantic_index::check_remote_backend_while_building(ctx);
    let checking = match check {
        crate::semantic_index::RemoteBackendCheck::Checking { base_url } => Some(base_url),
        _ => None,
    };
    let backend_unavailable = semantic_backend_unavailable_disclosure(ctx);
    let disclosure = if backend_unavailable.is_some() {
        None
    } else if let Some(base_url) = checking {
        Some(SemanticLaneDisclosure::new(&format!(
            "Checking the semantic backend ({base_url})"
        )))
    } else {
        semantic_lane_disclosure(ctx, snapshot, exact_match_files)
    };
    SemanticLaneState {
        semantic_status: if backend_unavailable.is_some() {
            "backend_unavailable"
        } else {
            semantic_status
        },
        backend_unavailable,
        disclosure,
    }
}

/// The disclosure for a semantic lane that is not serving, or `None` when it
/// is ready or turned off by configuration (the user asked for that, so there
/// is nothing to explain). `exact_match_files` is how many files the exact
/// pass matched, so a borrowed-index notice can say what it actually found.
fn semantic_lane_disclosure(
    ctx: &AppContext,
    status: &SemanticIndexStatus,
    exact_match_files: usize,
) -> Option<SemanticLaneDisclosure> {
    match status {
        SemanticIndexStatus::Ready { .. }
        | SemanticIndexStatus::Disabled
        | SemanticIndexStatus::Off(_) => None,
        SemanticIndexStatus::Failed(error) => {
            let error = error.trim().trim_end_matches('.');
            Some(SemanticLaneDisclosure::new(&format!(
                "Semantic search unavailable: {error}"
            )))
        }
        SemanticIndexStatus::Building { .. } if ctx.shared_artifacts_read_only() => {
            let notice = borrowed_semantic_loading_notice(exact_match_files);
            Some(SemanticLaneDisclosure {
                text: notice.clone(),
                note: notice,
            })
        }
        SemanticIndexStatus::Building { stage, .. }
            if stage == crate::semantic_index::WAITING_FOR_ONNX_RUNTIME_DOWNLOAD_STAGE =>
        {
            Some(SemanticLaneDisclosure::new(
                "Semantic search is waiting for the ONNX Runtime download to finish",
            ))
        }
        SemanticIndexStatus::Building { .. } if semantic_artifact_persisted(ctx) => {
            Some(SemanticLaneDisclosure::new("Semantic index is rebuilding"))
        }
        SemanticIndexStatus::Building { .. } => Some(SemanticLaneDisclosure {
            text:
                "Semantic index was building when this search ran; lexical fallback results follow."
                    .to_string(),
            ..SemanticLaneDisclosure::new("Semantic index is building")
        }),
    }
}

/// The line that opens a search reply served while a large batch of files is
/// being re-embedded. The results are real, but the semantic lane cannot match
/// the files whose vectors are masked, so the reader is told the lane is partial
/// and roughly how much of it is missing.
fn semantic_mass_refresh_disclosure(pending_files: usize) -> String {
    format!(
        "Semantic index is refreshing {pending_files} file(s); semantic results for those files are missing until the refresh finishes, so this ranking is partial."
    )
}

/// True when an earlier build left a persisted semantic index for this root,
/// which makes the build now running a rebuild. Without one it is the first
/// build, and calling it "rebuilding" tells a new user something happened
/// before that did not.
fn semantic_artifact_persisted(ctx: &AppContext) -> bool {
    let Some(root) = ctx.canonical_cache_root_opt() else {
        return false;
    };
    let Some(storage) = ctx.config().cache_storage_dir() else {
        return false;
    };
    let Ok(key) = ctx.memoized_readonly_artifact_cache_key(&root, &storage) else {
        return false;
    };
    storage
        .join("semantic")
        .join(key)
        .join("semantic.bin")
        .is_file()
}

/// Top semantic cosine below this floor means the embedder found nothing
/// genuinely relevant — the query likely whiffed. We don't show the raw score
/// (uncalibrated for ranking), but its absolute floor is a real signal: an
/// all-weak result set looks identical to a strong one without it.
const WEAK_MATCH_COSINE_FLOOR: f32 = 0.35;
const P2_CAP_PROTECTED_COSINE_FLOOR: f32 = WEAK_MATCH_COSINE_FLOOR;
const EXACT_NAME_DEFINITION_BOOST: f32 = 1.20;
const NATURAL_LANGUAGE_CLUSTER_CAP: usize = 2;
// Intentionally high: the default MiniLM scores are uncalibrated, so under-trigger rather than over-promise.
const HIGH_CONFIDENCE_COSINE_FLOOR: f32 = 0.60;

/// True when the best result's raw semantic cosine is below the weak floor.
/// Uses `semantic_score` (the raw cosine), not the fused `score`. Lexical-only
/// top results have no cosine and are not flagged here (lexical relevance is
/// judged differently).
fn results_are_low_confidence(results: &[HybridResult]) -> bool {
    results
        .first()
        .and_then(|r| r.semantic_score)
        .is_some_and(|cosine| cosine < WEAK_MATCH_COSINE_FLOOR)
}

#[cfg(test)]
fn format_semantic_text(
    results: &[HybridResult],
    project_root: &Path,
    more_available: bool,
    snippets_incomplete: bool,
    ctx: Option<&AppContext>,
) -> String {
    format_semantic_text_with_display_root(
        results,
        project_root,
        more_available,
        snippets_incomplete,
        ctx,
    )
}

#[cfg(test)]
fn format_semantic_text_with_display_root(
    results: &[HybridResult],
    display_root: &Path,
    more_available: bool,
    snippets_incomplete: bool,
    ctx: Option<&AppContext>,
) -> String {
    format_ranked_text(
        results,
        display_root,
        more_available,
        snippets_incomplete,
        ctx,
        None,
    )
}

/// The reply text for ranked results. `literal_absent` names a code literal
/// that occurs in no indexed file: the reply then opens by saying so and
/// calls its results similar, never matches.
#[cfg(test)]
fn format_ranked_text(
    results: &[HybridResult],
    display_root: &Path,
    more_available: bool,
    snippets_incomplete: bool,
    ctx: Option<&AppContext>,
    literal_absent: Option<&str>,
) -> String {
    format_ranked_text_counted(
        results,
        display_root,
        more_available,
        snippets_incomplete,
        ctx,
        literal_absent,
    )
    .0
}

pub(crate) fn format_ranked_text_counted(
    results: &[HybridResult],
    display_root: &Path,
    more_available: bool,
    snippets_incomplete: bool,
    ctx: Option<&AppContext>,
    literal_absent: Option<&str>,
) -> (String, usize) {
    if results.is_empty() {
        return ("Found 0 results.".to_string(), 0);
    }

    let (mut text, shown) = format_result_sections_counted(
        results,
        display_root,
        ctx,
        snippet_bounds::SEARCH_MAX_OUTPUT_BYTES,
        if literal_absent.is_some() {
            TextualHits::Similar
        } else {
            TextualHits::Matches
        },
    );
    if let Some(literal) = literal_absent {
        text = format!("{}\n\n{text}", absent_literal_line(literal));
    }
    // Drop the unconditional "[index: ready]" tag — it was pure per-call tax on
    // the common path. Degraded/building/unavailable paths carry their own
    // distinct "[semantic: ...]" labels, so absence of a label means ready.
    match literal_absent {
        Some(_) => text.push_str(&format!(
            "\n\n{}",
            SIMILAR_RESULTS_FOOTER.replace("{count}", &results.len().to_string())
        )),
        None => text.push_str(&format!("\n\nFound {} result(s).", results.len())),
    }
    if more_available {
        text.push_str(" More results available; raise topK to see more.");
    }
    // Recover the "did the search whiff" signal we lost by hiding the score:
    // one coarse flag when the top match is weak, so the agent reformulates or
    // falls back to grep instead of trusting a uniformly-weak ranking.
    if results_are_low_confidence(results) {
        text.push_str("\nTop match is weak — consider rephrasing or using grep for exact terms.");
    }
    // Only when snippet content was actually withheld (omitted for rank 4+, or
    // truncated within the top 3) — so the hint appears exactly when it's
    // actionable, not on every search.
    if snippets_incomplete {
        if ctx.map_or(true, |ctx| ctx.tool_enabled("aft_zoom")) {
            text.push_str(&format!(
                "\nZoom any result for full source: {} <file> <symbol>.",
                aft_base::host_tool_names::reply_tool_name("aft_zoom")
            ));
        } else {
            text.push_str("\nRead any result for full source: read <file> [startLine..endLine].");
        }
    }
    (text, shown)
}

fn format_grep_search_text(
    result: &GrepResult,
    project_root: &Path,
    interpreted_as: &str,
) -> String {
    let project_root = result_display_root(project_root);
    let base = crate::commands::grep::format_grep_text(result, project_root);
    format!("{base}\n[interpreted_as: {interpreted_as}]")
}

/// Reply text for a query against another project that has no AFT index: the
/// lines holding the query's literal text, if any, then one plain paragraph
/// saying that no index exists, how much of the project the literal scan
/// read, and to use grep for an exhaustive check.
fn unindexed_scan_text(
    result: &GrepResult,
    display_root: &Path,
    searched: &Path,
    query: &str,
) -> String {
    fn count(count: usize, noun: &str) -> String {
        if count == 1 {
            format!("1 {noun}")
        } else {
            format!("{count} {noun}s")
        }
    }
    let root = aft_base::windows_path::display_path_text(searched);
    let found = if result.total_matches == 0 {
        "found no line containing it".to_string()
    } else {
        format!(
            "found {} in {}",
            count(result.total_matches, "matching line"),
            count(result.files_with_matches, "file")
        )
    };
    let coverage = if result.walk_truncated {
        format!(
            "It read {} under {root} before its file or time limit stopped the scan; the rest of the project was not searched.",
            count(result.files_searched, "text file")
        )
    } else {
        format!(
            "It read all {} under {root}.",
            count(result.files_searched, "text file")
        )
    };
    let paragraph = format!(
        "No AFT index exists for {root}, so this query could not be ranked by meaning or keywords; AFT only looked for its exact text \"{query}\" and {found}. {coverage} Use grep with path for an exhaustive check, for example on one distinctive word of the query."
    );
    if result.matches.is_empty() {
        return paragraph;
    }
    // The listing's own footer would label the index state; the paragraph
    // below already says there is no index.
    let mut listed = result.clone();
    listed.index_status = IndexStatus::Ready;
    let listing = crate::commands::grep::format_grep_text(&listed, display_root);
    format!("{listing}\n\n{paragraph}")
}

/// Snippet line budget by global rank (0-based). The fused score is an
/// uncalibrated, scale-mixed artifact (raw cosine for semantic-only hits,
/// cosine×boost for lexically-co-matched hits), so it is NOT shown to the
/// agent — position conveys rank. We spend snippet tokens by rank instead: the
/// top hit is disproportionately likely to be the final answer (a fuller
/// preview there can save a follow-up aft_zoom), tail hits only need to be
/// identifiable. Snippets are limited to the top 3; rank 4+ shows the symbol
/// header only and the agent zooms the ones it cares about.
fn snippet_line_budget(global_rank: usize) -> usize {
    match global_rank {
        // Rank 0 gets a fuller preview: 10 lines was often half a real function,
        // forcing a zoom anyway and defeating the "preview saves a follow-up"
        // goal. 20 (capped at the symbol's real length) clears most functions.
        0 => 20,
        1 | 2 => 5,
        _ => 0,
    }
}

/// Replace each result's display snippet with source lines read on the fly from
/// disk, bounded by the rank budget. Snippets are display-only (they never
/// affect embeddings), so reading them at query time keeps the on-disk index
/// free of display text, lets snippet sizing change without a re-index, and
/// shows the current file content instead of whatever was captured at index
/// time. Only the top 3 carry snippets; rank 4+ get a header only and the agent
/// zooms the ones it cares about. Lexical rows keep their placeholder and file
/// summaries keep the generated summary (not source lines). Returns true when
/// any snippet was truncated or omitted, so the caller emits the zoom hint only
/// when it is actionable.
#[cfg(test)]
fn enrich_snippets_from_source(results: &mut [HybridResult], project_root: &Path) -> bool {
    enrich_snippets_from_source_with_context(results, project_root, None)
}

#[derive(Debug, Clone, Default)]
struct SnippetReadPlan {
    fixed_last_line: Option<usize>,
    summary_nonempty_lines: usize,
    ranges: Vec<std::ops::Range<usize>>,
    doc_targets: Vec<usize>,
}

impl SnippetReadPlan {
    fn include_through(&mut self, line: u32) {
        let line = line as usize;
        self.fixed_last_line = Some(
            self.fixed_last_line
                .map_or(line, |current| current.max(line)),
        );
    }

    fn include_summary_lines(&mut self, count: usize) {
        self.summary_nonempty_lines = self.summary_nonempty_lines.max(count);
    }

    fn is_satisfied(&self, line_index: usize, nonempty_lines: usize) -> bool {
        self.fixed_last_line
            .is_none_or(|last_line| line_index >= last_line)
            && nonempty_lines >= self.summary_nonempty_lines
    }
}

fn snippet_read_plans(
    results: &[HybridResult],
    project_root: &Path,
    ctx: Option<&AppContext>,
) -> (HashMap<PathBuf, SnippetReadPlan>, HashMap<usize, Symbol>) {
    let mut plans = HashMap::<PathBuf, SnippetReadPlan>::new();
    let mut rank0_targets = HashMap::new();

    for (rank, result) in results.iter().enumerate() {
        if snippet_set_by_engine(result) {
            continue;
        }

        let budget = snippet_line_budget(rank);
        if budget == 0 {
            continue;
        }

        let plan = plans.entry(result.file.clone()).or_default();
        if matches!(result.kind, SymbolKind::FileSummary) {
            plan.include_summary_lines(budget);
            continue;
        }

        plan.include_through(result.end_line);
        plan.ranges.push(
            result.start_line as usize
                ..(result.end_line as usize + 1).min(result.start_line as usize + budget),
        );
        if should_expand_rank0_snippet(rank, result, project_root) {
            let target =
                symbol_for_rank0_render(result, ctx).unwrap_or_else(|| symbol_from_result(result));
            plan.include_through(target.range.end_line);
            plan.doc_targets.push(target.range.start_line as usize);
            rank0_targets.insert(rank, target);
        }
    }

    (plans, rank0_targets)
}

fn read_bounded_snippet_lines(path: &Path, plan: SnippetReadPlan) -> Option<SnippetLines> {
    // A file an earlier phase of this request read is cut into lines from
    // those bytes; otherwise only the lines the plan needs are read.
    if let Some(file) = request_files::current().and_then(|files| files.kept(path)) {
        return bounded_snippet_lines_from(&mut file.bytes(), plan);
    }
    let _read = waits::time(waits::SearchWait::FileRead);
    let file = aft_base::call_places::open(path).ok()?;
    #[cfg(test)]
    crate::search_hot_path_measurements::record_file_read_path(path);
    #[cfg(test)]
    test_bridge::record_request_file_read(path);
    let size = file.metadata().map_or(0, |metadata| metadata.len());
    let mut reader = std::io::BufReader::new(CountedRead { file, read: 0 });
    let lines = bounded_snippet_lines_from(&mut reader, plan);
    crate::large_read::record(
        crate::large_read::Site::SnippetLines,
        size,
        reader.get_ref().read,
    );
    lines
}

/// A file read that counts the bytes it returned, for the large-read
/// counters.
struct CountedRead {
    file: fs::File,
    read: u64,
}

impl std::io::Read for CountedRead {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let count = std::io::Read::read(&mut self.file, buffer)?;
        self.read += count as u64;
        Ok(count)
    }
}

fn bounded_snippet_lines_from(
    reader: &mut impl std::io::BufRead,
    plan: SnippetReadPlan,
) -> Option<SnippetLines> {
    let mut lines = SnippetLines::default();
    let mut nonempty_lines = 0usize;
    let mut summary_kept = 0usize;
    let mut doc_start = 0usize;
    let mut doc_head = Vec::new();
    let mut ranges = plan.ranges.clone();
    while let Some((line, nonempty)) = read_bounded_snippet_line(reader).ok()? {
        let index = lines.len;
        if plan.doc_targets.contains(&index) {
            lines.doc_starts.insert(index, doc_start);
            ranges.push(doc_start..doc_start.saturating_add(RANK0_FULL_SNIPPET_MAX_LINES));
            lines.text.extend(doc_head.iter().cloned());
        }
        let summary = summary_kept < plan.summary_nonempty_lines && !line.trim().is_empty();
        summary_kept += usize::from(summary);
        if summary || ranges.iter().any(|range| range.contains(&index)) {
            lines.text.insert(index, line.clone());
        }
        if crate::commands::symbol_render::is_doc_comment_line(&line) {
            if doc_head.len() < RANK0_FULL_SNIPPET_MAX_LINES {
                doc_head.push((index, line));
            }
        } else {
            doc_head.clear();
            doc_start = index + 1;
        }
        nonempty_lines += usize::from(nonempty);
        lines.len += 1;
        if plan.is_satisfied(index, nonempty_lines) {
            break;
        }
    }
    Some(lines)
}

#[derive(Default)]
struct SnippetLines {
    len: usize,
    text: std::collections::BTreeMap<usize, String>,
    doc_starts: HashMap<usize, usize>,
}

impl SnippetLines {
    fn len(&self) -> usize {
        self.len
    }
    fn iter(&self) -> impl Iterator<Item = &String> {
        self.text.values()
    }
    fn joined(&self, range: std::ops::Range<usize>) -> String {
        range
            .map(|at| self.text.get(&at).expect("planned snippet line").as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl crate::commands::symbol_render::SymbolLines for SnippetLines {
    fn len(&self) -> usize {
        self.len
    }
    fn line(&self, index: usize) -> &str {
        self.text.get(&index).expect("planned symbol line")
    }
    fn doc_start(&self, start: usize) -> usize {
        self.doc_starts.get(&start).copied().unwrap_or(start)
    }
}

#[cfg(test)]
impl std::ops::Index<usize> for SnippetLines {
    type Output = String;
    fn index(&self, index: usize) -> &String {
        &self.text[&index]
    }
}

#[derive(Default)]
struct SnippetWhitespace {
    pending: [u8; 4],
    used: usize,
    expected: usize,
    nonempty: bool,
}

impl SnippetWhitespace {
    fn observe(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if self.nonempty {
                break;
            }
            if self.used == 0 {
                if byte < 0x80 {
                    self.nonempty = !(byte as char).is_whitespace();
                    continue;
                }
                self.expected = match byte {
                    0xc2..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xf4 => 4,
                    _ => {
                        self.nonempty = true;
                        continue;
                    }
                };
            } else if byte & 0xc0 != 0x80 {
                self.nonempty = true;
                continue;
            }
            self.pending[self.used] = byte;
            self.used += 1;
            if self.used == self.expected {
                self.nonempty = std::str::from_utf8(&self.pending[..self.used])
                    .map_or(true, |text| !text.chars().next().unwrap().is_whitespace());
                self.used = 0;
            }
        }
    }
}

fn read_bounded_snippet_line(
    reader: &mut impl std::io::BufRead,
) -> std::io::Result<Option<(String, bool)>> {
    // Four bytes per displayed character plus an incomplete trailing scalar
    // retain enough source for the existing character cap and marker. Discarded
    // bytes are still scanned for whitespace so summary line selection is unchanged.
    let byte_limit = snippet_bounds::SNIPPET_LINE_MAX_CHARS * 4 + 3;
    let mut retained = Vec::with_capacity(byte_limit);
    let mut whitespace = SnippetWhitespace::default();
    let mut any = false;
    let mut discarded = false;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            if !any {
                return Ok(None);
            }
            break;
        }
        any = true;
        let newline = chunk.iter().position(|&byte| byte == b'\n');
        let count = newline.unwrap_or(chunk.len());
        whitespace.observe(&chunk[..count]);
        let keep = count.min(byte_limit - retained.len());
        retained.extend_from_slice(&chunk[..keep]);
        discarded |= keep < count;
        reader.consume(count + usize::from(newline.is_some()));
        if newline.is_some() {
            if !discarded && retained.last() == Some(&b'\r') {
                retained.pop();
            }
            break;
        }
    }
    let nonempty = whitespace.nonempty || whitespace.used != 0;
    let text = String::from_utf8_lossy(&retained).into_owned();
    Ok(Some((
        snippet_bounds::cap_owned_snippet_line(text),
        nonempty,
    )))
}

#[cfg(test)]
#[test]
fn audit01_snippet_long_line_has_bounded_allocation_work() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("long.rs");
    fs::write(&file, "x".repeat(16 * 1024 * 1024)).unwrap();
    let plan = SnippetReadPlan {
        fixed_last_line: Some(0),
        summary_nonempty_lines: 0,
        ranges: vec![0..1],
        ..Default::default()
    };
    let (lines, bytes) =
        crate::test_allocations::count_bytes(|| read_bounded_snippet_lines(&file, plan).unwrap());
    assert!(bytes <= 64 * 1024, "line buffering allocated {bytes} bytes");
    assert!(lines[0].ends_with(snippet_bounds::SNIPPET_LINE_TRUNCATED_MARKER));
}

#[cfg(test)]
#[test]
fn audit01_snippet_preserves_unicode_whitespace_across_buffers() {
    for capacity in 1..=4 {
        let mut reader = std::io::BufReader::with_capacity(
            capacity,
            std::io::Cursor::new("\u{2003}\u{3000}\r\nx\n".as_bytes()),
        );
        assert_eq!(
            read_bounded_snippet_line(&mut reader).unwrap(),
            Some(("\u{2003}\u{3000}".to_string(), false))
        );
        assert_eq!(
            read_bounded_snippet_line(&mut reader).unwrap(),
            Some(("x".to_string(), true))
        );
        assert_eq!(read_bounded_snippet_line(&mut reader).unwrap(), None);
    }
}

#[cfg(test)]
#[test]
fn audit01_snippet_preserves_four_byte_characters_at_limit() {
    let source = format!("{}\r\n", "🙂".repeat(600));
    let mut reader = std::io::BufReader::with_capacity(1, std::io::Cursor::new(source.as_bytes()));
    assert_eq!(
        read_bounded_snippet_line(&mut reader).unwrap(),
        Some((
            format!(
                "{}{}",
                "🙂".repeat(snippet_bounds::SNIPPET_LINE_MAX_CHARS),
                snippet_bounds::SNIPPET_LINE_TRUNCATED_MARKER
            ),
            true
        ))
    );
}

fn enrich_snippets_from_source_with_context(
    results: &mut [HybridResult],
    project_root: &Path,
    ctx: Option<&AppContext>,
) -> bool {
    let _cost = telemetry::CostPhase::start("snippet");
    let (plans, rank0_targets) = snippet_read_plans(results, project_root, ctx);
    let file_lines = plans
        .into_iter()
        .map(|(path, plan)| {
            let lines = read_bounded_snippet_lines(&path, plan);
            (path, lines)
        })
        .collect::<HashMap<_, _>>();
    let mut incomplete = false;

    for (rank, result) in results.iter_mut().enumerate() {
        if snippet_set_by_engine(result) {
            continue;
        }

        let budget = snippet_line_budget(rank);
        if budget == 0 {
            // Header-only tier: a real body means there is more to see.
            if result.end_line >= result.start_line {
                incomplete = true;
            }
            result.snippet = String::new();
            continue;
        }

        let lines = file_lines
            .get(&result.file)
            .and_then(|lines| lines.as_ref());

        if matches!(result.kind, SymbolKind::FileSummary) {
            if result.textual_evidence && !result.snippet.is_empty() {
                continue;
            }
            if let Some(lines) = lines {
                result.snippet = lines
                    .iter()
                    .filter(|line| !line.trim().is_empty())
                    .take(budget)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("\n");
            }
            continue;
        }

        let Some(lines) = lines else {
            // File unreadable or gone — no snippet beats a stale one.
            result.snippet = String::new();
            continue;
        };

        // start_line/end_line are 0-based inclusive; +1 makes an exclusive bound.
        let start = (result.start_line as usize).min(lines.len());
        let end = ((result.end_line as usize) + 1).min(lines.len());
        if start >= end {
            result.snippet = String::new();
            continue;
        }

        if should_expand_rank0_snippet(rank, result, project_root) {
            let rendered =
                render_rank0_symbol_snippet(result, lines, ctx, rank0_targets.get(&rank));
            match rendered.status {
                BudgetedSymbolRenderStatus::Complete => {
                    // Append the full-body notice only for Complete so callers know
                    // they received the entire symbol source. Skip it for Truncated
                    // or Menu results.
                    result.snippet = append_rank0_full_symbol_notice(rendered.content);
                    continue;
                }
                BudgetedSymbolRenderStatus::Truncated | BudgetedSymbolRenderStatus::Menu => {
                    result.snippet = rendered.content;
                    incomplete = true;
                    continue;
                }
            }
        }

        let range_len = end - start;
        let shown = range_len.min(budget);
        let mut snippet = lines.joined(start..start + shown);
        let remaining = range_len - shown;
        if remaining > 0 {
            // "lines" is load-bearing: a bare "+N more" reads as "N more
            // results" to a weak model, prompting a wrong topK bump. This is
            // N more lines of THIS symbol's body — zoom to see them.
            snippet.push_str(&format!("\n+{remaining} more lines"));
            incomplete = true;
        }
        result.snippet = snippet;
    }

    incomplete
}

#[cfg(test)]
fn enrich_snippets_from_source_reference(
    results: &mut [HybridResult],
    project_root: &Path,
    ctx: Option<&AppContext>,
) -> bool {
    let mut file_lines: HashMap<PathBuf, Option<Vec<String>>> = HashMap::new();
    let mut incomplete = false;

    for (rank, result) in results.iter_mut().enumerate() {
        if snippet_set_by_engine(result) {
            continue;
        }

        let budget = snippet_line_budget(rank);
        if budget == 0 {
            if result.end_line >= result.start_line {
                incomplete = true;
            }
            result.snippet = String::new();
            continue;
        }

        let lines = file_lines.entry(result.file.clone()).or_insert_with(|| {
            waits::timed(waits::SearchWait::FileRead, || {
                fs::read_to_string(&result.file)
            })
            .ok()
            .map(|content| content.lines().map(str::to_string).collect())
        });

        if matches!(result.kind, SymbolKind::FileSummary) {
            if result.textual_evidence && !result.snippet.is_empty() {
                continue;
            }
            if let Some(lines) = lines {
                result.snippet = lines
                    .iter()
                    .filter(|line| !line.trim().is_empty())
                    .take(budget)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("\n");
            }
            continue;
        }

        let Some(lines) = lines else {
            result.snippet = String::new();
            continue;
        };

        let start = (result.start_line as usize).min(lines.len());
        let end = ((result.end_line as usize) + 1).min(lines.len());
        if start >= end {
            result.snippet = String::new();
            continue;
        }

        if should_expand_rank0_snippet(rank, result, project_root) {
            let rendered = render_rank0_symbol_snippet(result, lines, ctx, None);
            match rendered.status {
                BudgetedSymbolRenderStatus::Complete => {
                    result.snippet = append_rank0_full_symbol_notice(rendered.content);
                    continue;
                }
                BudgetedSymbolRenderStatus::Truncated | BudgetedSymbolRenderStatus::Menu => {
                    result.snippet = rendered.content;
                    incomplete = true;
                    continue;
                }
            }
        }

        let range_len = end - start;
        let shown = range_len.min(budget);
        let mut snippet = lines[start..start + shown].join("\n");
        let remaining = range_len - shown;
        if remaining > 0 {
            snippet.push_str(&format!("\n+{remaining} more lines"));
            incomplete = true;
        }
        result.snippet = snippet;
    }

    incomplete
}

fn render_rank0_symbol_snippet(
    result: &HybridResult,
    lines: &(impl crate::commands::symbol_render::SymbolLines + ?Sized),
    ctx: Option<&AppContext>,
    planned_target: Option<&Symbol>,
) -> crate::commands::symbol_render::BudgetedSymbolRender {
    let fallback_target;
    let target = match planned_target {
        Some(target) => target,
        None => {
            fallback_target =
                symbol_for_rank0_render(result, ctx).unwrap_or_else(|| symbol_from_result(result));
            &fallback_target
        }
    };
    let outline = ctx.and_then(|ctx| {
        if might_have_container_members(target) {
            build_container_outline(ctx, &result.file, target).ok()
        } else {
            None
        }
    });

    render_symbol_within_budget(
        target,
        lines,
        crate::parser::detect_language(&result.file),
        outline.as_ref(),
        RANK0_FULL_SNIPPET_MAX_LINES,
        ctx.map_or(true, |ctx| ctx.tool_enabled("aft_zoom")),
    )
}

fn symbol_for_rank0_render(ctx_result: &HybridResult, ctx: Option<&AppContext>) -> Option<Symbol> {
    let symbols = ctx?.provider().list_symbols(&ctx_result.file).ok()?;
    symbols
        .iter()
        .find(|symbol| symbol_matches_result(symbol, ctx_result, true))
        .cloned()
        .or_else(|| {
            symbols
                .into_iter()
                .find(|symbol| symbol_matches_result(symbol, ctx_result, false))
        })
}

fn symbol_matches_result(symbol: &Symbol, result: &HybridResult, exact_range: bool) -> bool {
    symbol.name == result.name
        && symbol.kind == result.kind
        && (!exact_range
            || (symbol.range.start_line == result.start_line
                && symbol.range.end_line == result.end_line))
}

fn symbol_from_result(result: &HybridResult) -> Symbol {
    Symbol {
        name: result.name.clone(),
        kind: result.kind.clone(),
        range: Range {
            start_line: result.start_line,
            start_col: 0,
            end_line: result.end_line,
            end_col: 0,
        },
        signature: None,
        scope_chain: Vec::new(),
        exported: result.exported,
        parent: None,
    }
}

fn append_rank0_full_symbol_notice(content: String) -> String {
    if content.is_empty() {
        RANK0_FULL_SYMBOL_NOTICE.to_string()
    } else {
        format!("{content}\n{RANK0_FULL_SYMBOL_NOTICE}")
    }
}

fn should_expand_rank0_snippet(rank: usize, result: &HybridResult, project_root: &Path) -> bool {
    rank == 0
        && result
            .semantic_score
            .is_some_and(|cosine| cosine >= HIGH_CONFIDENCE_COSINE_FLOOR)
        && !path_is_test_support_file(&result.file, project_root)
}

#[cfg(test)]
fn format_result_sections(results: &[HybridResult], project_root: &Path) -> String {
    format_result_sections_with_context(results, project_root, None)
}

/// Whether textual (lexical) hits may be called matches. They may not when
/// the query's literal occurs in no file: they only share words with it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TextualHits {
    Matches,
    Similar,
}

/// Label of a file holding a lexical hit for a literal that occurs nowhere.
const SIMILAR_LABEL: &str = " [similar]";

/// First line of a reply whose code literal occurs in no indexed file.
const ABSENT_LITERAL_LINE: &str =
    "No file contains `{literal}`. The files below only share words with it; none of them is a match.";

/// Count line of a reply whose results only share words with the literal.
const SIMILAR_RESULTS_FOOTER: &str = "Found {count} similar result(s).";

fn absent_literal_line(literal: &str) -> String {
    let text = if folder_scope::folder().is_some() {
        "No file in the requested folder contains `{literal}`. The files below only share words with it; none of them is a match."
    } else {
        ABSENT_LITERAL_LINE
    };
    text.replace("{literal}", literal)
}

#[cfg(test)]
fn format_result_sections_with_context(
    results: &[HybridResult],
    project_root: &Path,
    ctx: Option<&AppContext>,
) -> String {
    format_result_sections_labelled(results, project_root, ctx, TextualHits::Matches)
}

#[cfg(test)]
fn format_result_sections_labelled(
    results: &[HybridResult],
    project_root: &Path,
    ctx: Option<&AppContext>,
    textual_hits: TextualHits,
) -> String {
    format_result_sections_within_budget_labelled(
        results,
        project_root,
        ctx,
        snippet_bounds::SEARCH_MAX_OUTPUT_BYTES,
        textual_hits,
    )
}

/// Render the result sections, stopping once the text reaches `max_bytes`.
/// The budget is checked before each path, symbol header and snippet line is
/// appended, so nothing past the cut is rendered. A cut reply ends with a note
/// saying how many results were shown and how to narrow the search.
#[cfg(test)]
fn format_result_sections_within_budget(
    results: &[HybridResult],
    project_root: &Path,
    ctx: Option<&AppContext>,
    max_bytes: usize,
) -> String {
    format_result_sections_within_budget_labelled(
        results,
        project_root,
        ctx,
        max_bytes,
        TextualHits::Matches,
    )
}

/// [`format_result_sections_within_budget`], labelling each file that holds
/// a lexical hit as a match or, for an absent literal, as similar.
#[cfg(test)]
fn format_result_sections_within_budget_labelled(
    results: &[HybridResult],
    project_root: &Path,
    ctx: Option<&AppContext>,
    max_bytes: usize,
    textual_hits: TextualHits,
) -> String {
    format_result_sections_counted(results, project_root, ctx, max_bytes, textual_hits).0
}

fn format_result_sections_counted(
    results: &[HybridResult],
    project_root: &Path,
    ctx: Option<&AppContext>,
    max_bytes: usize,
    textual_hits: TextualHits,
) -> (String, usize) {
    let project_root = result_display_root(project_root);
    // Results arrive sorted by fused score desc. Group by file preserving
    // first-appearance order so the most relevant file's group renders first.
    // A BTreeMap would re-sort groups alphabetically by path and scramble the
    // ranking the agent relies on to read most-relevant-first. Snippet line
    // counts are budgeted by enrich_snippets_from_source; here each line is
    // capped in length and the whole reply is held to `max_bytes`.
    let annotations = ctx
        .map(|ctx| blast_radius_annotations(ctx, results))
        .unwrap_or_else(|| vec![None; results.len()]);
    let mut group_order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<(usize, &HybridResult)>> = HashMap::new();

    for (index, result) in results.iter().enumerate() {
        let display_path = result
            .file
            .strip_prefix(project_root)
            .unwrap_or(&result.file)
            .display()
            .to_string();
        if !groups.contains_key(&display_path) {
            group_order.push(display_path.clone());
        }
        groups
            .entry(display_path)
            .or_default()
            .push((index, result));
    }

    let mut out = snippet_bounds::BudgetedText::new(max_bytes);
    let mut shown = 0usize;
    'groups: for file in &group_order {
        let matching_line = groups[file].iter().find(|(_, result)| {
            matches!(result.kind, SymbolKind::FileSummary)
                && (result.textual_evidence || result.source == "lexical")
                && !result.snippet.trim().is_empty()
        });
        let mut header = if out.is_empty() {
            String::new()
        } else {
            "\n\n".to_string()
        };
        header.push_str(&aft_base::windows_path::display_path_text(Path::new(file)));
        if let Some((_, result)) = matching_line {
            header.push_str(&format!(":{}", display_line_number(result.start_line)));
        }
        let exact = groups[file].iter().any(|(_, result)| result.exact);
        let lexical = groups[file]
            .iter()
            .any(|(_, result)| result.source == "lexical");
        match textual_hits {
            TextualHits::Matches => {
                if exact {
                    header.push_str(" [exact]");
                }
                if lexical {
                    header.push_str(" [lexical match]");
                }
            }
            // The literal occurs in no file, so exact-tier evidence here is
            // only a declaration or mention of one of its words: similar too.
            TextualHits::Similar => {
                if lexical
                    || groups[file]
                        .iter()
                        .any(|(_, result)| result.textual_evidence)
                {
                    header.push_str(SIMILAR_LABEL);
                }
            }
        }
        if !out.push(&header) {
            break;
        }
        if let Some((index, result)) = matching_line {
            shown += 1;
            if !snippet_bounds::push_snippet_lines(&mut out, *index, &result.snippet) {
                break;
            }
        }

        // Three distinct indent levels disambiguate the three roles for a
        // weak model at a glance: file path at col 0 (with its `/` and
        // extension), symbol header at 2 spaces, snippet body at 6. Without
        // this, file paths and symbol headers were both at col 0 and could
        // only be told apart by parsing the "[kind] lines X-Y" suffix.
        for (index, result) in &groups[file] {
            if matching_line.is_some_and(|(matching_index, _)| matching_index == index) {
                continue;
            }
            if result.source == "lexical" && matches!(result.kind, SymbolKind::FileSummary) {
                // A lexical result without a readable source line keeps the file-level marker.
                shown += 1;
                continue;
            }
            let symbol_header = if matches!(result.kind, SymbolKind::FileSummary) {
                format!("\n  {} [file summary]", result.name)
            } else {
                format!(
                    "\n  {} [{}] lines {}-{}{}",
                    result.name,
                    symbol_kind_label(&result.kind),
                    display_line_number(result.start_line),
                    display_line_number(result.end_line),
                    annotations
                        .get(*index)
                        .and_then(|annotation| annotation.as_deref())
                        .unwrap_or("")
                )
            };
            if !out.push(&symbol_header) {
                break 'groups;
            }
            shown += 1;
            if !result.snippet.trim().is_empty()
                && !snippet_bounds::push_snippet_lines(&mut out, *index, &result.snippet)
            {
                break 'groups;
            }
        }
    }

    let cut = out.is_cut();
    let mut text = out.into_string();
    if cut {
        text.push_str(&format!(
            "\n\n(Output reached the {max_bytes}-byte limit after {shown} of {} results; the rest were not printed. Narrow the query or lower topK, or read a listed file for its full text.)",
            results.len()
        ));
    }
    (text, shown)
}

fn blast_radius_annotations(ctx: &AppContext, results: &[HybridResult]) -> Vec<Option<String>> {
    let Some((graph, view)) = warm_callgraph(ctx) else {
        return vec![None; results.len()];
    };
    // Callers in a file the request may not read are neither counted nor
    // named.
    let graph = graph.with_path_admission(folder_scope::member_admission(view.root()));

    let annotations = results
        .iter()
        .map(|result| blast_radius_annotation_for_result(&graph, &view, result))
        .collect();
    // A file whose slice could not be read looked absent, so the counts may
    // be short: leave every annotation out rather than show a wrong one.
    if crate::commands::data_callgraph::read_failure(&view).is_some() {
        return vec![None; results.len()];
    }
    annotations
}

/// The index store's call graph for `ctx`'s root when it is current now:
/// published, with no recorded edit waiting for it. Search annotates only
/// from such a graph; it never waits for a refresh or starts one.
fn warm_callgraph(
    ctx: &AppContext,
) -> Option<(
    crate::commands::data_callgraph::DataGraph,
    crate::data_layer::checkout::CheckoutView,
)> {
    let checkout = ctx
        .data_checkout()
        .filter(|checkout| checkout.checkout().planes().callgraph)?;
    let view = checkout.view().filter(|view| {
        view.status().callgraph == crate::data_layer::checkout::PlaneStatus::Ready
    })?;
    Some((view.callgraph(), view))
}

fn blast_radius_annotation_for_result(
    graph: &impl crate::callgraph_store::CallGraphRead,
    view: &crate::data_layer::checkout::CheckoutView,
    result: &HybridResult,
) -> Option<String> {
    if result.source == "lexical" || matches!(result.kind, SymbolKind::FileSummary) {
        return None;
    }
    if result.name.trim().is_empty() {
        return None;
    }
    if !crate::commands::data_callgraph::covers(view, &result.file) {
        return None;
    }

    let callers = known_callers(graph, &result.file, &result.name, 1, true).ok()?;
    let mut caller_basenames = Vec::new();
    let mut seen_files = HashSet::new();
    for group in &callers.callers {
        if seen_files.insert(group.file.clone()) {
            caller_basenames.push(compact_caller_basename(&group.file));
        }
    }

    let mut suffix = format!("  ↩{}", callers.total_callers);
    if !caller_basenames.is_empty() {
        let more = caller_basenames.len() > 2;
        let names = caller_basenames
            .iter()
            .take(2)
            .cloned()
            .collect::<Vec<_>>()
            .join(",");
        suffix.push(' ');
        suffix.push_str(&names);
        if more {
            suffix.push_str(",…");
        }
    }
    Some(suffix)
}

fn compact_caller_basename(file: &str) -> String {
    let basename = Path::new(file)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(file);
    truncate_chars(basename, 18)
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars();
    let truncated = chars.by_ref().take(max_chars).collect::<String>();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

fn result_to_json(result: &HybridResult) -> serde_json::Value {
    let is_file_level = matches!(result.kind, SymbolKind::FileSummary);
    let is_matching_line = is_file_level
        && (result.textual_evidence || snippet_set_by_engine(result))
        && !result.snippet.trim().is_empty();
    let (start_line, end_line) = if is_file_level && !is_matching_line {
        (serde_json::Value::Null, serde_json::Value::Null)
    } else {
        (
            serde_json::json!(display_line_number(result.start_line)),
            serde_json::json!(display_line_number(result.end_line)),
        )
    };

    let mut row = serde_json::json!({
        "file": result.file.display().to_string(),
        "name": result.name,
        "kind": result.kind,
        "start_line": start_line,
        "end_line": end_line,
        "location": if is_matching_line { "matching line" } else if is_file_level { "[file summary]" } else { "line range" },
        "score": result.score,
        "source": result.source,
        "semantic_score": result.semantic_score,
        "lexical_score": result.lexical_score,
        "hybrid_boosted": result.hybrid_boosted,
        "exact": result.exact,
    });
    snippet_bounds::set_structured_snippet(&mut row, &result.snippet);
    row
}

/// One ranked file as a search result: its first listed line in the
/// `GrepLine` shape, plus every listed line and how many more the file has.
fn ranked_file_to_json(file: &regex_route::RankedFile, source: &'static str) -> serde_json::Value {
    let mut value = grep_match_to_json(&file.lines[0], source);
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "lines".to_string(),
            serde_json::Value::Array(
                file.lines
                    .iter()
                    .map(crate::commands::grep::match_fields)
                    .collect(),
            ),
        );
        object.insert(
            "more_in_file".to_string(),
            serde_json::json!(file.more_in_file),
        );
    }
    value
}

fn grep_match_to_json(grep_match: &GrepMatch, source: &'static str) -> serde_json::Value {
    let mut row = crate::commands::grep::match_to_json(grep_match);
    row["kind"] = serde_json::json!("GrepLine");
    row["source"] = serde_json::json!(source);
    row
}

fn display_line_number(line: u32) -> u32 {
    line.saturating_add(1)
}

fn semantic_status_label(status: &SemanticIndexStatus) -> &'static str {
    match status {
        SemanticIndexStatus::Ready { .. } => "ready",
        SemanticIndexStatus::Building { .. } => "building",
        SemanticIndexStatus::Disabled => "disabled",
        SemanticIndexStatus::Off(_) => meaning_off::STATUS,
        // A failed index needs an install, a reconfigure, or a restart; no word
        // here should suggest an attempt is under way. `unavailable` is the
        // existing search-reply word for "this lane will not serve your query".
        SemanticIndexStatus::Failed(_) => "unavailable",
    }
}

fn interpreted_as_label(mode: SearchMode) -> &'static str {
    match mode {
        SearchMode::Regex => "regex",
        SearchMode::Literal => "literal",
        SearchMode::Semantic => "semantic",
        SearchMode::Hybrid => "hybrid",
    }
}

/// Honest `interpreted_as` for a response built on a semantic-unavailable
/// fallback path. The query may have been *routed* as semantic/hybrid, but if
/// semantic never executed, the field must report what actually produced the
/// results — otherwise an agent reads "hybrid" and trusts a semantic ranking
/// that never ran. `lexical_ran` is true when the lexical (trigram) lane
/// produced the returned results; otherwise we report the routed mode (the
/// attempt), with the `semantic_unavailable`/`status` fields conveying that it
/// could not run.
fn fallback_executed_label(mode: SearchMode, lexical_ran: bool) -> &'static str {
    if lexical_ran {
        "lexical"
    } else {
        interpreted_as_label(mode)
    }
}

fn query_kind_label(kind: QueryKind) -> &'static str {
    match kind {
        QueryKind::Identifier => "Identifier",
        QueryKind::Mixed => "Mixed",
        QueryKind::ErrorCode => "ErrorCode",
        QueryKind::Path => "Path",
        QueryKind::Regex => "Regex",
        QueryKind::NaturalLanguage => "NaturalLanguage",
    }
}

/// Strip one matched surrounding delimiter from a literal query. Quotes and
/// backticks are recognized because all three can select the code-literal
/// route; mismatched or already stripped input is left unchanged.
fn strip_surrounding_quotes(query: &str) -> &str {
    let trimmed = query.trim();
    if trimmed.len() < 2 {
        return query;
    }
    let first = trimmed.chars().next().unwrap();
    let last = trimmed.chars().next_back().unwrap();
    if matches!(first, '"' | '\'' | '`') && first == last {
        let mut chars = trimmed.chars();
        chars.next();
        chars.next_back();
        return chars.as_str();
    }
    query
}

fn extracted_tokens_all_short(query: &str, shape: &QueryShape) -> bool {
    let tokens = query_shape::extract_tokens(query, shape);
    !tokens.is_empty() && tokens.iter().all(|token| token.len() < 3)
}

pub fn humanize_degraded_reasons(reasons: &[String]) -> Vec<String> {
    reasons.iter().map(|code| humanize_one(code)).collect()
}

fn humanize_one(code: &str) -> String {
    if code == "home_root" {
        return "Project root is set to your home directory; large file-system indexes are disabled to avoid scanning the whole home tree.".into();
    }
    if code == "watcher_unavailable" {
        return "file watcher unavailable; continuing without live external-change invalidation"
            .to_string();
    }
    format!("(Degraded: {})", code)
}

fn degraded_warning(ctx: &AppContext) -> String {
    let mut text = "Lexical search ran in degraded full-file-scan mode.".to_string();
    let reasons = ctx.degraded_reasons();
    if !reasons.is_empty() {
        text.push_str(" Reasons: ");
        text.push_str(&humanize_degraded_reasons(&reasons).join("; "));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::first_text_wait::test_signals::{Exit as FirstTextWaitExit, EXITED, STARTED};
    use super::matching_source_cache::MatchingSourceCache;
    use super::*;

    use crate::config::{Config, SemanticBackend, SemanticBackendConfig};
    use crate::context::AppContext;
    use crate::data_layer::runtime::DataCheckout;
    use crate::executor::JobCancellation;
    use crate::parser::TreeSitterProvider;
    use crate::semantic_index::SemanticIndex;
    use aft_engine::test_bridge::search_misc::semantic::{
        from_local_provider_for_test, with_query_budget_for_test, LocalEmbeddingProvider,
    };

    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex, OnceLock};
    use std::thread;
    use std::time::Duration;

    thread_local! {
        static FIRST_SEARCH_INDEX_LOAD_WAIT_BUDGET_OVERRIDE: std::cell::Cell<Option<Duration>> =
            const { std::cell::Cell::new(None) };
        /// Lets a test publish a trigram index while the search sees it as still loading.
        static SEARCH_INDEX_LOAD_WAIT_HOOK: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
            const { std::cell::RefCell::new(None) };
    }

    fn semantic_request(query: &str, top_k: usize) -> RawRequest {
        serde_json::from_value(serde_json::json!({
            "id": "semantic-search-test",
            "command": "semantic_search",
            "query": query,
            "top_k": top_k,
        }))
        .expect("build semantic search request")
    }

    /// A search request with its own id. Embedding counts are recorded in a
    /// process-wide map keyed by request id and reset whenever a request with
    /// that id starts, so a test that reads them must not share the id other
    /// tests running in parallel use.
    fn semantic_request_with_id(id: &str, query: &str, top_k: usize) -> RawRequest {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "command": "semantic_search",
            "query": query,
            "top_k": top_k,
        }))
        .expect("build semantic search request")
    }

    fn semantic_request_with_hint(query: &str, top_k: usize, hint: &str) -> RawRequest {
        serde_json::from_value(serde_json::json!({
            "id": "semantic-search-test",
            "command": "semantic_search",
            "query": query,
            "top_k": top_k,
            "hint": hint,
        }))
        .expect("build semantic search request")
    }

    fn response_value(response: Response) -> serde_json::Value {
        serde_json::to_value(response).expect("serialize response")
    }

    fn test_context(project_root: &Path) -> AppContext {
        crate::test_context(
            Box::new(TreeSitterProvider::new()),
            Config {
                project_root: Some(project_root.to_path_buf()),
                ..Config::default()
            },
        )
    }

    const STATUS_PATTERN: &str = "needle_(one|two)";
    const STATUS_PROSE: &str = "scheduler drains the work queue";
    const SCAN_STATUS: &str = "Search status: answered by a filesystem scan.";
    const SPLIT_STATUS: &str = "Search status: ranked results partial; pattern coverage complete.";
    const BUILDING_HEADER: &str =
        "Semantic index was building when this search ran; lexical fallback results follow.";
    const PARTIAL_STATUS: &str = "Search status: partial/incomplete.";
    const PAGE_TRAILER: &str = "shown 1 of 2 ranked results (cap)";

    fn search_status_fixture() -> (tempfile::TempDir, PathBuf, AppContext) {
        let project = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(project.path()).unwrap();
        for (file, suffix) in [("a.rs", "one"), ("b.rs", "two")] {
            std::fs::write(
                root.join(file),
                format!("// {STATUS_PROSE}\npub fn needle_{suffix}() {{}}\n"),
            )
            .unwrap();
        }
        std::fs::write(root.join("other.rs"), "pub fn unrelated() {}\n").unwrap();
        let ctx = test_context(&root);
        ctx.update_config(|config| {
            config.indexes.trigram = true;
            config.indexes.semantic = true;
        });
        (project, root, ctx)
    }

    fn search_status_building(ctx: &AppContext) {
        *ctx.semantic_index_status().write().unwrap() = SemanticIndexStatus::Building {
            stage: "embedding".into(),
            files: None,
            entries_done: None,
            entries_total: None,
        };
    }

    fn search_status_request(pattern: &str, top_k: usize, query: Option<&str>) -> RawRequest {
        let mut req = semantic_request("", top_k);
        req.params["pattern"] = serde_json::json!(pattern);
        if let Some(query) = query {
            req.params["query"] = serde_json::json!(query);
        }
        req
    }

    fn search_status_render(response: &Response, complete: bool) -> String {
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["complete"], complete, "{response:?}");
        let text = crate::subc_format::format_response("search", response, false);
        if complete {
            assert!(
                !text
                    .lines()
                    .any(|line| line.starts_with("Search status:") && line.contains("partial")),
                "{text}"
            );
        }
        text
    }

    fn assert_status_line(text: &str, expected: &str) {
        assert!(text.lines().any(|line| line == expected), "{text}");
    }

    #[test]
    fn search_status_unobserved_pattern_can_complete_on_disk_and_from_index() {
        let (_project, root, ctx) = search_status_fixture();
        let response =
            handle_semantic_search(&search_status_request(STATUS_PATTERN, 10, None), &ctx);
        assert_eq!(response.data["result_count"], 2);
        assert_eq!(
            response.data["lanes"]["semantic"]["reason"],
            "runtime_not_observed"
        );
        assert_status_line(&search_status_render(&response, true), SCAN_STATUS);

        install_ready_search_index(&ctx, &root);
        let response =
            handle_semantic_search(&search_status_request(STATUS_PATTERN, 1, None), &ctx);
        assert_eq!(response.data["result_count"], 1);
        assert_eq!(
            response.data["lanes"]["semantic"]["reason"],
            "runtime_not_observed"
        );
        let text = search_status_render(&response, true);
        assert_status_line(&text, "trigram: ready");
        assert!(text.contains(PAGE_TRAILER), "{text}");
    }

    #[test]
    fn search_status_cold_pattern_absence_is_complete_while_meaning_builds() {
        let (_project, _root, ctx) = search_status_fixture();
        ctx.update_config(|config| config.indexes.trigram = false);
        search_status_building(&ctx);
        let request = search_status_request("missing_(one|two)", 10, None);
        let response = handle_semantic_search(&request, &ctx);
        assert_eq!(response.data["semantic_status"], "building");
        assert_eq!(response.data["result_count"], 0);
        let text = search_status_render(&response, true);
        assert_status_line(&text, "[pattern: no match]");
        assert_status_line(&text, SCAN_STATUS);
        assert_status_line(&text, "trigram: unavailable: disabled");
        assert!(
            !text.contains(TRIGRAM_BUILDING_BOUNDED_WALK_DISCLOSURE),
            "{text}"
        );

        let request = search_status_request(STATUS_PATTERN, 1, None);
        let response = handle_semantic_search(&request, &ctx);
        let text = search_status_render(&response, false);
        assert!(
            !text.contains(TRIGRAM_BUILDING_BOUNDED_WALK_DISCLOSURE),
            "{text}"
        );
    }

    fn search_status_publish_meaning(ctx: &AppContext, root: &Path) -> Arc<AtomicUsize> {
        let calls = Arc::new(AtomicUsize::new(0));
        let (started, _) = std::sync::mpsc::channel();
        *ctx.semantic_embedding_model().lock() = Some(from_local_provider_for_test(
            Box::new(BlockingLocalProvider {
                calls: Arc::clone(&calls),
                started,
                gate: Arc::new((Mutex::new(true), Condvar::new())),
            }),
            root.to_path_buf(),
        ));
        *ctx.semantic_index().write().unwrap() = Some(SemanticIndex::new(root.to_path_buf(), 3));
        *ctx.semantic_index_status().write().unwrap() = SemanticIndexStatus::ready();
        calls
    }

    fn assert_pattern_examined(response: &Response, examined: usize, capped: bool) {
        let summary = &response.data["pattern_summary"];
        assert_eq!(summary["candidate_files"], 2, "{summary}");
        assert_eq!(summary["files_examined"], examined, "{summary}");
        assert_eq!(summary["examination_capped"], capped, "{summary}");
    }

    #[test]
    fn search_status_split_header_reports_when_meaning_was_building() {
        let (_project, root, ctx) = search_status_fixture();
        install_ready_search_index(&ctx, &root);
        search_status_building(&ctx);
        let req = search_status_request(STATUS_PATTERN, 1, Some(STATUS_PROSE));
        let response = handle_semantic_search(&req, &ctx);
        assert_pattern_examined(&response, 2, false);
        assert_eq!(response.data["pattern_summary"]["files_matched"], 2);
        let text = search_status_render(&response, false);
        assert_status_line(&text, BUILDING_HEADER);
        assert_status_line(&text, "semantic: building");
        assert_status_line(&text, SPLIT_STATUS);
    }

    #[test]
    fn search_status_split_coverage_survives_meaning_building_to_ready_transition() {
        let (_project, root, ctx) = search_status_fixture();
        install_ready_search_index(&ctx, &root);
        search_status_building(&ctx);
        let req = search_status_request(STATUS_PATTERN, 1, Some(STATUS_PROSE));
        let (_, Some((pattern, prepared))) = entry::SearchInput::parse(&req)
            .map(|input| (input.query, input.pattern))
            .unwrap()
        else {
            panic!("expected a compiled pattern")
        };
        let extensions = crate::commands::semantic_search::planner::install_defaults();
        let source = RuntimeReadinessSource { ctx: &ctx };
        let readiness = extensions.sample_readiness(&extensions::Root::new(
            &root,
            &source as &dyn extensions::ReadinessSource,
        ));
        let plan = split_query_plan(extensions, STATUS_PROSE, &readiness);
        let (_, mut response) = handle_split_search(
            &req,
            &ctx,
            paging::parse_public_page_request(&req.params).unwrap(),
            extensions,
            plan,
            &root,
            STATUS_PROSE,
            pattern,
            &prepared.compiled,
            false,
            None,
            None,
        );
        assert_eq!(response.data["semantic_status"], "building");
        assert_eq!(response.data["engine_capped"], false);

        // The labels sample readiness after ranking finished.
        search_status_publish_meaning(&ctx, &root);
        SearchLaneStatus::observe_current(&ctx).attach_labels(&mut response, &ctx, &req);
        assert_pattern_examined(&response, 2, false);
        assert_eq!(response.data["lanes"]["semantic"]["status"], "ready");
        let text = search_status_render(&response, false);
        assert_status_line(&text, SPLIT_STATUS);
        assert_status_line(&text, BUILDING_HEADER);
        assert_status_line(&text, "semantic: ready");
        assert!(text.contains(PAGE_TRAILER), "{text}");
    }

    #[test]
    fn search_status_split_distinguishes_display_cut_from_examination_limit() {
        let (_project, root, ctx) = search_status_fixture();
        install_ready_search_index(&ctx, &root);
        let calls = search_status_publish_meaning(&ctx, &root);
        let req = search_status_request(STATUS_PATTERN, 1, Some(STATUS_PROSE));
        let response = handle_semantic_search(&req, &ctx);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_pattern_examined(&response, 2, false);
        let text = search_status_render(&response, true);
        assert_status_line(&text, "trigram: ready");
        assert_status_line(&text, "semantic: ready");
        assert!(text.contains(PAGE_TRAILER), "{text}");

        regex_route::MAX_EXAMINED_FILES_OVERRIDE.set(Some(1));
        let response = handle_semantic_search(&req, &ctx);
        regex_route::MAX_EXAMINED_FILES_OVERRIDE.set(None);
        assert_pattern_examined(&response, 1, true);
        assert_eq!(response.data["status"], "ready");
        let text = search_status_render(&response, false);
        assert_status_line(&text, PARTIAL_STATUS);
        assert!(text.contains("examined 1 of 2 candidate files"), "{text}");
        assert!(text.contains("shown 1 of ≥2 results (budget)"), "{text}");
        assert!(!text.contains(SPLIT_STATUS), "{text}");
    }

    #[test]
    fn search_status_split_does_not_certify_an_unverified_candidate() {
        let (_project, root, ctx) = search_status_fixture();
        install_ready_search_index(&ctx, &root);
        search_status_building(&ctx);
        // The text index still admits this path, but the file is no longer text.
        std::fs::write(root.join("b.rs"), b"\x00needle_two").unwrap();
        let req = search_status_request(STATUS_PATTERN, 1, Some(STATUS_PROSE));
        let response = handle_semantic_search(&req, &ctx);
        assert_pattern_examined(&response, 2, false);
        assert_eq!(response.data["pattern_summary"]["files_matched"], 1);
        let text = search_status_render(&response, false);
        assert_status_line(&text, PARTIAL_STATUS);
        assert!(!text.contains(SPLIT_STATUS), "{text}");
    }

    #[test]
    fn search_status_worker_scope_and_head_scope_explain_unobserved_meaning_differently() {
        use crate::run_tool_call::{prepare_tool_call, ToolCallContext};

        let (_project, root, ctx) = search_status_fixture();
        install_ready_search_index(&ctx, &root);
        for (worker_session, expected) in [
            (true, "semantic: unavailable (meaning search runs only for projects a main agent has open)"),
            (false, "semantic: no index ready or building for this project; open it in a main session or use grep"),
        ] {
            // The route resolves the caller's role before passing it to tool dispatch.
            let route = ToolCallContext {
                project_root: root.clone(),
                request_id: format!("search-scope-{worker_session}"),
                worker_session,
                ..ToolCallContext::default()
            };
            let args = serde_json::json!({"pattern": STATUS_PATTERN, "topK": 1});
            let format = crate::subc_format::FormatContext::from_tool_call("search", &args, &root);
            let prepared = prepare_tool_call("search", args, &format, &route, &ctx, None)
                .unwrap_or_else(|_| panic!("expected a search request for worker_session={worker_session}"));
            let response = handle_semantic_search(prepared.request(), &ctx);
            assert_eq!(response.data["lanes"]["semantic"]["reason"], "runtime_not_observed");
            assert_status_line(&search_status_render(&response, true), expected);
        }
    }

    fn first_text_index_fixture() -> (tempfile::TempDir, PathBuf, Arc<AppContext>) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        std::fs::write(root.join("main.rs"), "pub fn first_index_needle() {}\n").unwrap();
        let ctx = Arc::new(crate::test_context(
            Box::new(TreeSitterProvider::new()),
            Config {
                project_root: Some(root.clone()),
                storage_dir: Some(dir.path().join("storage")),
                indexes: crate::config::IndexesConfig {
                    trigram: true,
                    semantic: false,
                    callgraph: true,
                },
                ..Config::default()
            },
        ));
        (dir, root, ctx)
    }

    #[test]
    fn first_text_index_search_returns_promptly_at_text_publication() {
        let (_dir, root, ctx) = first_text_index_fixture();
        let _hold =
            aft_engine::test_bridge::display_data::data_layer::runtime::hold_builds_for_test(&root);
        let _graph_hold =
            aft_engine::test_bridge::display_data::data_layer::checkout::hold_call_graph_for_test(
                &root,
            );
        aft_engine::test_bridge::display_data::surfaces::bind_for_test(&ctx);
        assert!(first_text_index_wait_needed(&ctx));
        let (started, waiting) = std::sync::mpsc::channel();
        let worker_ctx = Arc::clone(&ctx);
        let worker = thread::spawn(move || {
            STARTED.set(Some(started));
            handle_semantic_search(&semantic_request("first_index_needle", 5), &worker_ctx)
        });
        // Wait until the search has sampled the building state and captured the
        // readiness generation. Publication must wake it even if it has not
        // parked on the condition variable yet.
        waiting.recv().expect("search entered the first-text wait");
        let checkout = ctx.data_checkout().unwrap();
        let generation = checkout.checkout().readiness_generation();
        assert!(checkout.checkout().publish_text_first().unwrap());
        assert_ne!(checkout.checkout().readiness_generation(), generation);
        let response = worker.join().expect("search completes at text publication");
        assert!(response.success, "{:?}", response.data);
        assert!(
            response.data["results"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["file"]
                    .as_str()
                    .is_some_and(|file| Path::new(file) == root.join("main.rs"))),
            "{:?}",
            response.data
        );
        assert!(!checkout.first_text_building());
    }

    #[test]
    fn first_text_index_search_times_out_after_eight_seconds_with_unchanged_refusal() {
        let (_dir, root, ctx) = first_text_index_fixture();
        let _hold =
            aft_engine::test_bridge::display_data::data_layer::runtime::hold_builds_for_test(&root);
        aft_engine::test_bridge::display_data::surfaces::bind_for_test(&ctx);
        let req = semantic_request("first_index_needle", 5);
        let expected = SearchLaneStatus::observe_current(&ctx)
            .refusal(&req, &ctx)
            .unwrap();
        let started = Instant::now();
        let response = handle_semantic_search(&req, &ctx);
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_secs(8),
            "returned after {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(10),
            "returned after {elapsed:?}"
        );
        assert_eq!(response_value(response), response_value(expected));
    }

    #[test]
    fn first_text_index_search_does_not_wait_when_disabled_or_failed() {
        for failed in [false, true] {
            let (_dir, root, ctx) = first_text_index_fixture();
            let _hold =
                aft_engine::test_bridge::display_data::data_layer::runtime::hold_builds_for_test(
                    &root,
                );
            if !failed {
                ctx.update_config(|config| config.indexes.trigram = false);
            }
            aft_engine::test_bridge::display_data::surfaces::bind_for_test(&ctx);
            if failed {
                ctx.data_checkout().unwrap().note_outcome_for_test::<()>(
                    "build",
                    &Err(crate::data_layer::checkout::DataError::Store(
                        "test build failed".into(),
                    )),
                );
            }
            assert!(!first_text_index_wait_needed(&ctx));
            // The hook signals immediately before a readiness condition-variable wait.
            let (started, waiting) = std::sync::mpsc::channel();
            STARTED.set(Some(started));
            let response = handle_semantic_search(&semantic_request("first_index_needle", 5), &ctx);
            let hook = STARTED.take();
            assert!(!response.success, "{:?}", response.data);
            assert!(matches!(
                waiting.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ));
            drop(hook);
        }
    }

    #[test]
    fn first_text_index_search_wakes_on_build_failure() {
        assert_first_text_wait_exit(
            FirstTextWaitExit::Failure,
            "search_lanes_unavailable",
            |checkout, _| {
                checkout.note_outcome_for_test::<()>(
                    "build",
                    &Err(crate::data_layer::checkout::DataError::Store(
                        "test build failed".into(),
                    )),
                );
            },
        );
    }

    #[test]
    fn first_text_index_search_observes_cancellation_on_poll() {
        assert_first_text_wait_exit(
            FirstTextWaitExit::Cancelled,
            "request_cancelled",
            |_, token| token.request_cancel(),
        );
    }

    fn assert_first_text_wait_exit(
        expected: FirstTextWaitExit,
        code: &str,
        trigger: impl FnOnce(&DataCheckout, &JobCancellation),
    ) {
        let (_dir, root, ctx) = first_text_index_fixture();
        let _hold =
            aft_engine::test_bridge::display_data::data_layer::runtime::hold_builds_for_test(&root);
        aft_engine::test_bridge::display_data::surfaces::bind_for_test(&ctx);
        let checkout = ctx.data_checkout().unwrap();
        let token = JobCancellation::new();
        let worker_token = token.clone();
        let (started, waiting) = std::sync::mpsc::channel();
        let (exited, exit) = std::sync::mpsc::channel();
        let (replied, reply) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            let _cancel = crate::executor::install_job_cancellation(worker_token);
            STARTED.set(Some(started));
            EXITED.set(Some(exited));
            let response = handle_semantic_search(&semantic_request("first_index_needle", 5), &ctx);
            replied.send((response, Instant::now())).unwrap();
        });

        // The worker has captured its readiness generation. A build failure
        // changes that generation; cancellation leaves it unchanged.
        let hang_catch = Duration::from_secs(5);
        waiting
            .recv_timeout(hang_catch)
            .expect("search entered the first-text wait");
        let generation = checkout.checkout().readiness_generation();
        let triggered_at = Instant::now();
        trigger(&checkout, &token);
        let (reason, exited_at) = exit
            .recv_timeout(hang_catch)
            .expect("first-text wait exited");
        eprintln!(
            "first-text {reason:?}: trigger to wait exit {:?}",
            exited_at.duration_since(triggered_at)
        );
        assert_eq!(reason, expected);
        assert_eq!(
            checkout.checkout().readiness_generation() != generation,
            expected == FirstTextWaitExit::Failure
        );
        let (response, replied_at) = reply.recv_timeout(hang_catch).expect("search replied");
        eprintln!(
            "first-text {reason:?}: wait exit to response {:?}",
            replied_at.duration_since(exited_at)
        );
        assert_eq!(response.data["code"], code);
        worker.join().unwrap();
    }

    #[test]
    fn first_text_index_search_respects_request_deadline() {
        let (_dir, root, ctx) = first_text_index_fixture();
        let _hold =
            aft_engine::test_bridge::display_data::data_layer::runtime::hold_builds_for_test(&root);
        aft_engine::test_bridge::display_data::surfaces::bind_for_test(&ctx);
        let (exited, exit) = std::sync::mpsc::channel();
        EXITED.set(Some(exited));
        let started = Instant::now();
        let _budget = crate::bounded_io::enter(Some(crate::bounded_io::Budget::after(
            Duration::from_millis(80),
        )));
        let response = handle_semantic_search(&semantic_request("first_index_needle", 5), &ctx);
        assert_eq!(response.data["code"], "search_lanes_unavailable");
        let (reason, exited_at) = exit.try_recv().expect("first-text wait exited");
        assert_eq!(reason, FirstTextWaitExit::Timeout);
        let waited = exited_at.duration_since(started);
        assert!(waited >= Duration::from_millis(80), "{waited:?}");
        // The wait's own limit is 8 s, so a timeout well before it can only
        // come from the 80 ms request budget. A slow runner may add a lot to
        // 80 ms, so this bound stays far from both.
        assert!(waited < Duration::from_secs(4), "{waited:?}");
    }

    #[tokio::test]
    async fn first_text_index_deferred_search_releases_executor_for_publication() {
        use super::first_text_wait::test_signals::{BeforeWait, BEFORE_WAIT};
        use crate::context::Executor;
        use crate::executor::Lane;
        use crate::path_identity::ProjectRootId;
        use crate::response_finalize::{DeferredResponseWake, DispatchOutcome};
        use tokio::time::timeout_at;
        let (_dir, root, ctx) = first_text_index_fixture();
        let _hold =
            aft_engine::test_bridge::display_data::data_layer::runtime::hold_builds_for_test(&root);
        aft_engine::test_bridge::display_data::surfaces::bind_for_test(&ctx);
        assert!(first_text_index_wait_needed(&ctx));
        let executor = Executor::new();
        let root_id = ProjectRootId::from_path(&root).unwrap();
        executor.register_actor(root_id.clone(), Arc::clone(&ctx));
        let worker_ctx = Arc::clone(&ctx);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (arrived, waiting) = tokio::sync::oneshot::channel();
        let (resume, held) = tokio::sync::oneshot::channel();
        let wake = DeferredResponseWake::default();
        let setup_wake = wake.clone();
        let cold_slot = crate::capture::Slot::new(2048);
        let setup_slot = cold_slot.clone();
        let reply_deadline = Instant::now() + Duration::from_secs(60);
        let hang_deadline = tokio::time::Instant::from_std(reply_deadline);
        let (setup, _) = executor.submit_cancellable_async(
            root_id.clone(),
            Lane::HeavyInit,
            "cold-search-setup".into(),
            Box::new(move |_| {
                let _wake = setup_wake.install();
                let _display = crate::capture::enter(Some(setup_slot));
                BEFORE_WAIT.set(Some(BeforeWait {
                    arrived,
                    resume: held,
                }));
                let DispatchOutcome::Deferred(pending) = handle_first_index_search_deferred(
                    &semantic_request("first_index_needle", 5),
                    worker_ctx,
                    false,
                    reply_deadline,
                    None,
                ) else {
                    panic!("cold search defers");
                };
                tx.send(pending).ok().unwrap();
                Response::success("cold-search-setup", serde_json::json!({}))
            }),
        );
        assert!(
            timeout_at(hang_deadline, setup)
                .await
                .expect("search setup must release the executor")
                .expect("executor delivers the setup result")
                .success
        );
        let mut pending = rx.await.expect("setup returned the pending search");
        // Hold the continuation at readiness-wait entry so its eight-second
        // budget doesn't race executor scheduling. The Mutating job must finish
        // while the search is still pending.
        timeout_at(hang_deadline, waiting)
            .await
            .expect("search must reach the readiness wait")
            .expect("search worker arrived at the readiness wait");
        assert!((pending.poll)(&ctx).is_none());
        let publish_ctx = Arc::clone(&ctx);
        let published = executor.submit_async(
            root_id,
            Lane::Mutating,
            "publish-text".into(),
            Box::new(move |_| {
                assert!(publish_ctx
                    .data_checkout()
                    .unwrap()
                    .checkout()
                    .publish_text_first()
                    .unwrap());
                Response::success("publish-text", serde_json::json!({}))
            }),
        );
        assert!(
            timeout_at(hang_deadline, published)
                .await
                .expect("publication must not wait for the pending search")
                .expect("executor delivered the publication result")
                .success,
            "publication is not blocked by the waiting search"
        );
        resume
            .send(())
            .expect("search is held at the readiness wait");
        timeout_at(hang_deadline, wake.notified())
            .await
            .expect("search must signal completion after publication");
        let response = (pending.poll)(&ctx).expect("completion wake delivers the search reply");
        assert!(response.success, "{:?}", response.data);

        let warm_slot = crate::capture::Slot::new(cold_slot.detail_limit());
        let _display = crate::capture::enter(Some(warm_slot.clone()));
        let warm = handle_semantic_search(&semantic_request("first_index_needle", 5), &ctx);
        assert!(warm.success, "{:?}", warm.data);

        let record = |slot: crate::capture::Slot| {
            let Some(crate::capture::Facts::Search(facts)) = slot.take() else {
                panic!("a successful search must capture counts and results");
            };
            assert!(facts.shown_results > 0);
            assert_eq!(facts.shown_files, 1);
            let counts = (
                facts.shown_results,
                facts.shown_files,
                facts.result_count,
                facts.file_count,
            );
            let detail = facts
                .detail(serde_json::Map::new(), slot.detail_limit())
                .unwrap();
            assert_eq!(detail["files"][0]["path"], "main.rs");
            assert!(detail["files"][0]["results"][0]["snippet"]
                .as_str()
                .is_some_and(|text| text.contains("first_index_needle")));
            (counts, detail)
        };
        assert_eq!(record(cold_slot), record(warm_slot));
    }

    #[test]
    fn first_text_index_deferred_search_delivers_cancel_drain_and_timeout_terminals() {
        use crate::response_finalize::{DispatchOutcome, PendingResponses};
        for ending in ["cancel", "drain", "timeout"] {
            let (_dir, root, ctx) = first_text_index_fixture();
            let _hold =
                aft_engine::test_bridge::display_data::data_layer::runtime::hold_builds_for_test(
                    &root,
                );
            aft_engine::test_bridge::display_data::surfaces::bind_for_test(&ctx);
            let req = semantic_request("first_index_needle", 5);
            let timeout = if ending == "timeout" {
                Duration::from_millis(80)
            } else {
                Duration::from_secs(5)
            };
            let DispatchOutcome::Deferred(response) = handle_first_index_search_deferred(
                &req,
                Arc::clone(&ctx),
                false,
                Instant::now() + timeout,
                None,
            ) else {
                panic!("cold search must defer");
            };
            let mut pending = PendingResponses::default();
            pending.register(response).ok().unwrap();
            assert!(pending.poll_ready(&ctx).is_empty());
            let terminal = if ending == "drain" {
                pending.drain_on_shutdown_with(&ctx)
            } else {
                if ending == "cancel" {
                    assert!(pending.cancel_request(&req.id));
                }
                let limit = Instant::now() + Duration::from_secs(30);
                loop {
                    let ready = pending.poll_ready(&ctx);
                    if !ready.is_empty() {
                        break ready;
                    }
                    assert!(Instant::now() < limit, "no terminal for {ending}");
                    thread::sleep(Duration::from_millis(5));
                }
            };
            assert_eq!(terminal.len(), 1);
            assert_eq!(terminal[0].response.id, req.id);
            assert!(!terminal[0].response.success);
            if ending != "timeout" {
                assert_eq!(terminal[0].response.data["code"], "request_cancelled");
            }
            assert!(pending.is_empty());
            assert!(pending.poll_ready(&ctx).is_empty());
        }
    }

    /// A project holding `files`, with a ready trigram index, semantic
    /// search off and the presence-check counters reset.
    fn presence_project(files: &[(&str, &str)]) -> (tempfile::TempDir, AppContext) {
        let project = tempfile::tempdir().expect("project");
        let root = fs::canonicalize(project.path()).expect("canonical root");
        for (relative, text) in files {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
            fs::write(path, text).expect("write fixture");
        }
        let ctx = test_context(&root);
        *ctx.semantic_index_status().write().unwrap() = SemanticIndexStatus::Disabled;
        aft_engine::test_bridge::display_data::surfaces::serve_text_index_for_test(&ctx);
        take_literal_presence_counts();
        (project, ctx)
    }

    fn presence_search(ctx: &AppContext, query: &str, top_k: usize, offset: usize) -> String {
        let request: RawRequest = serde_json::from_value(serde_json::json!({
            "id": "literal-presence-test",
            "command": "semantic_search",
            "query": query,
            "top_k": top_k,
            "offset": offset,
        }))
        .expect("request");
        let response = response_value(handle_semantic_search(&request, ctx));
        assert_eq!(response["success"], true, "{response}");
        response["text"].as_str().expect("text").to_string()
    }

    #[test]
    fn external_search_paths_are_absolute_for_walk_and_ready_index() {
        let projects = tempfile::tempdir().expect("projects");
        let storage = tempfile::tempdir().expect("storage");
        let external = projects.path().join("project-a");
        let session = projects.path().join("project-b");
        for root in [&external, &session] {
            std::fs::create_dir_all(root.join("src")).unwrap();
            std::fs::write(
                root.join("src/lib.rs"),
                "pub fn handle_request(token: &str) -> bool { !token.is_empty() }\n// (?=handle_request)\n",
            )
            .unwrap();
            assert!(std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(root)
                .status()
                .unwrap()
                .success());
        }
        let external = std::fs::canonicalize(external).unwrap();
        let requested = crate::path_identity::normalize_path(&external);
        assert!(!requested.to_string_lossy().starts_with(r"\\?\"));
        let session = std::fs::canonicalize(session).unwrap();
        let context = |root: &Path| {
            let ctx = test_context(root);
            ctx.update_config(|config| {
                config.storage_dir = Some(storage.path().to_path_buf());
                config.indexes.semantic = false;
            });
            ctx
        };
        let caller = context(&session);
        let indexed = context(&external);
        let requests = [
            (
                "query",
                serde_json::json!({"query": "handle_request", "hint": "literal"}),
            ),
            ("pattern", serde_json::json!({"pattern": "handle_request"})),
            (
                "split",
                serde_json::json!({"query": "handle_request", "pattern": "handle_request"}),
            ),
            (
                "literal fallback",
                serde_json::json!({"query": "(?=handle_request)"}),
            ),
            (
                "nearest name",
                serde_json::json!({"query": "handle_requesx"}),
            ),
        ];
        // Rendered relative paths use this platform's separator (`src\lib.rs` on Windows).
        let relative = Path::new("src").join("lib.rs").display().to_string();
        for ready in [false, true] {
            if ready {
                aft_engine::test_bridge::display_data::surfaces::serve_text_index_for_test(
                    &indexed,
                );
                // Git can answer too late for one bind on a busy computer. The
                // search then reads the files, and a later one finds the index:
                // after a failed bind, that is a minute later.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(150);
                while crate::commands::data_search::ExternalSearch::of(&caller, &external).is_none()
                {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the index never served"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            } else {
                assert!(
                    crate::commands::data_search::ExternalSearch::of(&caller, &external).is_none()
                );
            }
            for (route, params) in &requests {
                // Suggestions and automatic regex-to-literal recovery belong
                // to the engine; an unindexed walk has neither route.
                if !ready && matches!(*route, "nearest name" | "literal fallback") {
                    continue;
                }
                let mut req = semantic_request("", 5);
                req.params = params.clone();
                req.params["path"] = serde_json::json!(requested);
                let response = crate::tools_test_support::with_generous_scan_budgets(|| {
                    handle_semantic_search(&req, &caller)
                });
                assert!(response.success, "{route}, ready={ready}: {response:?}");
                let text = response.data["text"].as_str().expect("text");
                assert!(
                    text.contains(&requested.join(&relative).display().to_string()),
                    "{route}, ready={ready}: {text}"
                );
                assert!(!text.contains(r"\\?\"), "{route}, ready={ready}: {text}");
                if !ready && matches!(*route, "pattern" | "split") {
                    for prefix in ["No AFT index is available for", "Use grep with path"] {
                        assert!(
                            text.contains(&format!("{prefix} {}", requested.display())),
                            "{route}: {text}"
                        );
                    }
                }
                assert!(
                    !text.lines().any(|line| line.starts_with(&relative)),
                    "{route}, ready={ready}: {text}"
                );
                if ready {
                    assert_eq!(
                        response.data["fully_degraded"], false,
                        "{route}: {response:?}"
                    );
                }
                if ready && *route == "literal fallback" {
                    assert_eq!(response.data["interpreted_as"], "literal", "{text}");
                }
                if *route == "split" {
                    assert!(
                        !text.contains(&format!("defined in {relative}")),
                        "pattern summary must also identify the external project: {text}"
                    );
                }
            }
        }
        // An external request must not change later rendering in its own root.
        let response = handle_semantic_search(&semantic_request("handle_request", 5), &indexed);
        let text = response.data["text"].as_str().unwrap();
        assert!(text.contains(&relative), "{text}");
        assert!(!text.contains(&requested.display().to_string()), "{text}");
    }

    #[test]
    fn external_search_presentation_restores_after_nested_calls_and_panics() {
        let root = Path::new("project");
        assert_eq!(result_display_root(root), root);
        let panic = std::panic::catch_unwind(|| {
            with_absolute_result_paths(|| {
                assert_eq!(result_display_root(root), Path::new(""));
                with_absolute_result_paths(|| assert_eq!(result_display_root(root), Path::new("")));
                assert_eq!(result_display_root(root), Path::new(""));
                panic!("test presentation cleanup");
            });
        });
        assert!(panic.is_err());
        assert_eq!(result_display_root(root), root);
    }

    #[test]
    fn path_lookup_filters_before_sorting_unrelated_files() {
        let (project, ctx) = presence_project(&[("src/indexed.rs", "pub fn indexed() {}\n")]);
        for file in 0..32 {
            fs::write(
                project.path().join(format!("src/unrelated_{file}.rs")),
                "pub fn unrelated() {}\n",
            )
            .unwrap();
        }
        fs::write(
            project.path().join("src/new-file.rs"),
            "pub fn fresh() {}\n",
        )
        .unwrap();
        crate::search_hot_path_measurements::reset();
        let text = presence_search(&ctx, "where is new-file.rs", 10, 0);
        assert!(text.contains("new-file.rs"), "{text}");
        let counts = crate::search_hot_path_measurements::counts();
        assert_eq!(counts.project_walks, 1, "{counts:?}");
        assert!(counts.project_walk_entries >= 34, "{counts:?}");
        assert_eq!(counts.project_walk_files, 1, "{counts:?}");
    }

    #[test]
    fn path_lookup_keeps_live_unindexed_filename_matches() {
        let (project, ctx) = presence_project(&[("src/indexed.rs", "pub fn indexed() {}\n")]);
        fs::write(
            project.path().join("src/new-file.rs"),
            "pub fn fresh() {}\n",
        )
        .unwrap();
        crate::search_hot_path_measurements::reset();
        let text = presence_search(&ctx, "where is new-file.rs", 10, 0);
        assert!(text.contains("new-file.rs"), "{text}");
        assert!(crate::search_hot_path_measurements::counts().project_walks >= 1);
    }

    #[test]
    fn path_lookup_discloses_only_matching_excluded_test_files() {
        let (_project, ctx) = presence_project(&[
            ("docs/notes.md", "See new-file.rs for the syntax.\n"),
            ("tests/new-file.rs", "fn example() {}\n"),
            ("fixtures/new-file.rs", "fn fixture() {}\n"),
        ]);
        let note = "Matching test or test-support files were excluded. Use includeTests: true to include them.";
        for semantic_fallback in [true, false] {
            *ctx.semantic_index_status().write().unwrap() = if semantic_fallback {
                building("embedding")
            } else {
                SemanticIndexStatus::Disabled
            };
            for watcher_live in [false, true] {
                with_watcher_live_for_test(watcher_live, || {
                    for (query, include_tests, expected_notice) in [
                        ("where is new-file.rs", false, true),
                        ("where is new-file.rs", true, false),
                        ("where is notes.md", false, false),
                    ] {
                        let mut request = semantic_request(query, 10);
                        request.params["include_tests"] = serde_json::json!(include_tests);
                        let response = handle_semantic_search(&request, &ctx);
                        assert!(response.success, "{:?}", response.data);
                        let rendered =
                            crate::subc_format::format_response("search", &response, false);
                        if semantic_fallback {
                            assert!(
                                rendered.contains("lexical fallback results follow"),
                                "{rendered}"
                            );
                        }
                        assert_eq!(
                            rendered.lines().filter(|line| *line == note).count(),
                            usize::from(expected_notice),
                            "{rendered}"
                        );
                        let results = response.data["results"].as_array().unwrap();
                        for expected_path in ["tests/new-file.rs", "fixtures/new-file.rs"] {
                            assert_eq!(
                                results
                                    .iter()
                                    .any(|result| result["file"].as_str().is_some_and(|path| path
                                        .replace('\\', "/")
                                        .ends_with(expected_path))),
                                include_tests,
                                "{rendered}"
                            );
                        }
                    }
                });
            }
        }
    }

    const BASH_WAIT_DETACH_ABSENT: &str = "No file contains `bash_wait_detach(`.";

    /// The common case: the first exact candidate holds the literal. One file
    /// is read and the corpus is never scanned.
    #[test]
    fn literal_held_by_the_first_exact_candidate_reads_one_file_and_no_corpus() {
        let (_project, ctx) = presence_project(&[(
            "src/run.rs",
            "pub fn bash_wait_detach(task: u32) {\n    drop(task);\n}\n",
        )]);
        let text = presence_search(&ctx, "bash_wait_detach(", 10, 0);
        assert!(!text.contains("No file contains"), "{text}");
        assert_eq!(
            take_literal_presence_counts(),
            (1, 0),
            "(files read, corpus scans): {text}"
        );
    }

    /// The literal is held only by a test file, which the request's exact
    /// candidates leave out: the candidates do not hold it, so the corpus is
    /// scanned exactly once and finds it.
    #[test]
    fn literal_held_only_outside_the_candidates_scans_the_corpus_once() {
        let (_project, ctx) = presence_project(&[
            (
                "src/config.rs",
                "pub fn defaults() {\n    let bash_wait_detach = true;\n    drop(bash_wait_detach);\n}\n",
            ),
            ("tests/run_test.rs", "fn runs() {\n    bash_wait_detach(1);\n}\n"),
        ]);
        let text = presence_search(&ctx, "bash_wait_detach(", 10, 0);
        assert!(!text.contains("No file contains"), "{text}");
        let (_, corpus_scans) = take_literal_presence_counts();
        assert_eq!(corpus_scans, 1, "{text}");
    }

    /// Running out of reads before the check finishes settles nothing, so
    /// the reply makes no absence claim; with room to finish, the same
    /// project gets the claim.
    #[test]
    fn exhausted_presence_bound_makes_no_absence_claim() {
        let files = [(
            "src/config.rs",
            "pub fn defaults() {\n    let bash_wait_detach = true;\n    drop(bash_wait_detach);\n}\n",
        )];
        let (_project, ctx) = presence_project(&files);
        LITERAL_PRESENCE_MAX_READS_OVERRIDE.with(|limit| limit.set(Some(0)));
        let bounded = presence_search(&ctx, "bash_wait_detach(", 10, 0);
        LITERAL_PRESENCE_MAX_READS_OVERRIDE.with(|limit| limit.set(None));
        assert!(!bounded.contains("No file contains"), "{bounded}");
        assert!(!bounded.contains("[similar]"), "{bounded}");

        let (_project, ctx) = presence_project(&files);
        let unbounded = presence_search(&ctx, "bash_wait_detach(", 10, 0);
        assert!(
            unbounded.starts_with(BASH_WAIT_DETACH_ABSENT),
            "{unbounded}"
        );
    }

    /// The answer is settled once per query: a later page reuses it and
    /// reads no file and scans no corpus, while still saying the same thing.
    #[test]
    fn later_pages_reuse_the_presence_answer() {
        let (_project, ctx) = presence_project(&[
            (
                "src/config.rs",
                "pub fn defaults() {\n    let bash_wait_detach = true;\n    drop(bash_wait_detach);\n}\n",
            ),
            ("config/settings.toml", "bash_wait_detach = true\n"),
            ("docs/bash.md", "Use bash to wait for a task, then detach it.\n"),
        ]);
        let first = presence_search(&ctx, "bash_wait_detach(", 1, 0);
        assert!(first.starts_with(BASH_WAIT_DETACH_ABSENT), "{first}");
        let (first_reads, first_scans) = take_literal_presence_counts();
        assert!(
            first_reads > 0 && first_scans == 1,
            "{first_reads} {first_scans}"
        );

        let second = presence_search(&ctx, "bash_wait_detach(", 1, 1);
        assert!(second.starts_with(BASH_WAIT_DETACH_ABSENT), "{second}");
        assert_eq!(take_literal_presence_counts(), (0, 0), "{second}");
    }

    /// Files that hold every trigram of `bash_wait_detach(` (the call `each(`
    /// supplies `ch(`) without holding the literal. They sit under `tests/`,
    /// so the request's exact candidates leave them out and only the corpus
    /// stage reads them.
    const NEAR_HOLDER_TEST_FILE: &str =
        "fn near() {\n    let bash_wait_detach = 1;\n    each(bash_wait_detach);\n}\n";

    const ONLY_NAMES_IT: (&str, &str) = (
        "src/config.rs",
        "pub fn defaults() {\n    let bash_wait_detach = true;\n    drop(bash_wait_detach);\n}\n",
    );

    /// Running out of reads in the corpus stage, after every exact candidate
    /// was read and none held the literal, settles nothing: no absence claim.
    #[test]
    fn presence_bound_exhausted_in_the_corpus_stage_makes_no_absence_claim() {
        let files = [
            ONLY_NAMES_IT,
            ("tests/near_a_test.rs", NEAR_HOLDER_TEST_FILE),
            ("tests/near_b_test.rs", NEAR_HOLDER_TEST_FILE),
        ];
        // One read for the exact candidate and one corpus file; the second
        // corpus file is past the bound.
        let (_project, ctx) = presence_project(&files);
        LITERAL_PRESENCE_MAX_READS_OVERRIDE.with(|limit| limit.set(Some(2)));
        let bounded = presence_search(&ctx, "bash_wait_detach(", 10, 0);
        LITERAL_PRESENCE_MAX_READS_OVERRIDE.with(|limit| limit.set(None));
        assert_eq!(take_literal_presence_counts(), (2, 1), "{bounded}");
        assert!(!bounded.contains("No file contains"), "{bounded}");
        assert!(!bounded.contains("[similar]"), "{bounded}");

        // With room to read every possible holder, none holds it.
        let (_project, ctx) = presence_project(&files);
        let unbounded = presence_search(&ctx, "bash_wait_detach(", 10, 0);
        assert!(
            unbounded.starts_with(BASH_WAIT_DETACH_ABSENT),
            "{unbounded}"
        );
    }

    /// A possible holder the corpus stage cannot read (gone from disk since
    /// it was indexed) might hold the literal: no absence claim.
    #[test]
    fn unreadable_corpus_holder_makes_no_absence_claim() {
        let (project, ctx) = presence_project(&[
            ONLY_NAMES_IT,
            (
                "tests/gone_test.rs",
                "fn gone() {\n    bash_wait_detach(1);\n}\n",
            ),
        ]);
        let root = fs::canonicalize(project.path()).unwrap();
        fs::remove_file(root.join("tests/gone_test.rs")).unwrap();
        let text = presence_search(&ctx, "bash_wait_detach(", 10, 0);
        let (_, corpus_scans) = take_literal_presence_counts();
        assert_eq!(corpus_scans, 1, "{text}");
        assert!(!text.contains("No file contains"), "{text}");
        assert!(!text.contains("[similar]"), "{text}");
    }

    /// A presence check that reads its files in steps gives the same answer
    /// as the whole read: here, the absence claim.
    #[test]
    fn streamed_presence_check_gives_the_whole_read_answer() {
        let files = [
            ONLY_NAMES_IT,
            ("tests/near_a_test.rs", NEAR_HOLDER_TEST_FILE),
        ];
        for step in [1, 3, 8, 64] {
            let (_project, ctx) = presence_project(&files);
            let text = test_bridge::large_read::with_test_steps(step, 0, || {
                presence_search(&ctx, "bash_wait_detach(", 10, 0)
            });
            assert!(
                text.starts_with(BASH_WAIT_DETACH_ABSENT),
                "step {step}: {text}"
            );
        }
    }

    /// A streamed check that runs out of time inside a file makes
    /// no claim, and that answer is kept for the query like any deadline
    /// answer: the next page reads nothing and still makes no claim.
    #[test]
    fn presence_deadline_inside_a_file_is_kept_as_undetermined() {
        // The exact candidate is kept by the exact pass with its stamp and
        // checked from those bytes; the near holder is read from disk.
        let (_project, ctx) = presence_project(&[
            ONLY_NAMES_IT,
            ("tests/near_a_test.rs", NEAR_HOLDER_TEST_FILE),
        ]);
        let first = test_bridge::large_read::with_test_steps(8, 0, || {
            PRESENCE_CLOCK_ADVANCE.with(|clock| clock.set(Some(Duration::from_secs(60))));
            let text = presence_search(&ctx, "bash_wait_detach(", 1, 0);
            PRESENCE_CLOCK_ADVANCE.with(|clock| clock.set(None));
            text
        });
        assert!(!first.contains("No file contains"), "{first}");
        let (reads, _) = take_literal_presence_counts();
        assert!(reads > 0, "{first}");
        let second = test_bridge::large_read::with_test_steps(8, 0, || {
            presence_search(&ctx, "bash_wait_detach(", 1, 1)
        });
        assert!(!second.contains("No file contains"), "{second}");
        assert_eq!(take_literal_presence_counts(), (0, 0), "{second}");
    }

    /// A check cancelled part way through a file makes no claim and is not
    /// kept: the next request settles it again and gets the claim.
    #[test]
    fn cancelled_presence_check_is_not_kept() {
        // The exact candidate is kept by the exact pass with its stamp and
        // checked from those bytes; the near holder is read from disk.
        let (_project, ctx) = presence_project(&[
            ONLY_NAMES_IT,
            ("tests/near_a_test.rs", NEAR_HOLDER_TEST_FILE),
        ]);
        let first = test_bridge::large_read::with_test_steps(8, 0, || {
            PRESENCE_CANCELLED_FOR_TEST.with(|cancelled| cancelled.set(true));
            let text = presence_search(&ctx, "bash_wait_detach(", 1, 0);
            PRESENCE_CANCELLED_FOR_TEST.with(|cancelled| cancelled.set(false));
            text
        });
        assert!(!first.contains("No file contains"), "{first}");
        take_literal_presence_counts();
        let second = test_bridge::large_read::with_test_steps(8, 0, || {
            presence_search(&ctx, "bash_wait_detach(", 10, 0)
        });
        assert!(second.starts_with(BASH_WAIT_DETACH_ABSENT), "{second}");
        let (reads, _) = take_literal_presence_counts();
        assert!(reads > 0, "{second}");
    }

    /// A request cancelled while its presence check runs keeps nothing in
    /// the memo, whether the files it checks are read whole (the check runs
    /// on to its end) or in steps (the check stops at the next step): the
    /// next request settles the answer again.
    #[test]
    fn cancelled_request_keeps_no_presence_answer() {
        for large in [false, true] {
            let (_project, ctx) = presence_project(&[
                ONLY_NAMES_IT,
                ("tests/near_a_test.rs", NEAR_HOLDER_TEST_FILE),
            ]);
            let token = crate::executor::JobCancellation::new();
            let first = {
                let _installed = crate::executor::install_job_cancellation(token.clone());
                let cancel = token.clone();
                PRESENCE_CHECK_STARTED.with(|hook| {
                    *hook.borrow_mut() = Some(Box::new(move || cancel.request_cancel()));
                });
                let threshold = if large { 0 } else { u64::MAX };
                // A cancelled request may fail, so its reply is not checked.
                let request: RawRequest = serde_json::from_value(serde_json::json!({
                    "id": "literal-presence-test",
                    "command": "semantic_search",
                    "query": "bash_wait_detach(",
                    "top_k": 10,
                    "offset": 0,
                }))
                .expect("request");
                let reply = test_bridge::large_read::with_test_steps(8, threshold, || {
                    response_value(handle_semantic_search(&request, &ctx))
                });
                PRESENCE_CHECK_STARTED.with(|hook| *hook.borrow_mut() = None);
                reply
            };
            assert!(token.cancel_already_requested(), "large {large}: {first}");
            let (reads, _) = take_literal_presence_counts();
            assert!(reads > 0, "large {large}: the check never ran: {first}");
            let second = presence_search(&ctx, "bash_wait_detach(", 10, 0);
            assert!(
                second.starts_with(BASH_WAIT_DETACH_ABSENT),
                "large {large}: {second}"
            );
            let (reads, _) = take_literal_presence_counts();
            assert!(
                reads > 0,
                "large {large}: the cancelled request's answer was kept: {second}"
            );
        }
    }

    /// Mark the semantic lane ready with an empty resident index, so a test
    /// can exercise the walk routes aft_search takes while the trigram lane
    /// is not ready.
    fn install_ready_semantic_lane(ctx: &AppContext, project_root: &Path) {
        *ctx.semantic_index()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(
            crate::semantic_index::SemanticIndex::new(project_root.to_path_buf(), 384),
        );
        *ctx.semantic_index_status()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = SemanticIndexStatus::Ready {
            refreshing: Vec::new(),
            accounting: Default::default(),
        };
    }

    #[test]
    fn skipped_semantic_rows_disclose_partial_coverage_without_ready_footer() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("healthy.rs"),
            "pub fn healthy_value() {}\n",
        )
        .unwrap();
        let ctx = test_context(root.path());
        install_ready_semantic_lane(&ctx, root.path());
        install_ready_search_index(&ctx, root.path());
        ctx.semantic_index()
            .write()
            .unwrap()
            .as_mut()
            .unwrap()
            .apply_refused_rows_update(std::collections::BTreeMap::from([(
                root.path().join("poison.rs"),
                1,
            )]));
        let response = response_value(handle_semantic_search(
            &semantic_request("healthy_.*", 10),
            &ctx,
        ));
        assert_eq!(response["complete"], false, "{response}");
        assert_eq!(response["status"], "partial");
        assert_eq!(response["semantic_gap"]["skipped_chunks"], 1);
        let text = response["text"].as_str().unwrap();
        assert!(
            text.contains(
                "semantic search is incomplete: 1 chunks skipped because the embedding provider refused them: poison.rs"
            ),
            "{text}"
        );
        assert!(text.contains("poison.rs"), "{text}");
        assert!(!text.contains("semantic: ready"), "{text}");
    }

    fn install_ready_search_index(ctx: &AppContext, _project_root: &Path) {
        aft_engine::test_bridge::display_data::surfaces::serve_text_index_for_test(ctx);
    }

    #[test]
    fn identifier_capped_exhausted_page_keeps_availability_and_budget_disclosure() {
        let project = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(project.path()).unwrap();
        // Exact evidence is depth-exempt. Exhausting that lane does not undo
        // the separate cap on the identifier's lexical fallback input.
        for index in 0..3201 {
            std::fs::write(
                root.join(format!("needle_{index:04}.rs")),
                "// needle_symbol\n",
            )
            .unwrap();
        }
        let ctx = test_context(&root);
        install_ready_search_index(&ctx, &root);
        let extensions = crate::commands::semantic_search::planner::install_defaults();
        let plan = split_query_plan(
            extensions,
            "needle_symbol",
            &extensions::Readiness::new(false, true, true),
        );
        assert_eq!(plan.shape, SearchShape::Identifier);
        assert!(plan.contains(SearchLaneKind::Exact));
        assert!(plan.contains(SearchLaneKind::Semantic));
        assert!(!plan.contains(SearchLaneKind::Symbol));
        let ranking = run_engine_ranking(
            "identifier-capped-exhausted-page",
            &ctx,
            &root,
            "needle_symbol",
            "needle_symbol",
            true,
            Vec::new(),
            paging::parse_public_page_request(&serde_json::json!({"offset": 3201, "topK": 1}))
                .unwrap(),
            extensions,
            &plan,
            None,
            None,
        )
        .unwrap();
        assert_eq!(ranking.exact_match_files, 3201);
        assert!(ranking.results.is_empty());
        assert!(ranking.engine_capped);
        assert!(
            ranking.more_available,
            "a capped engine cannot claim exhaustion"
        );
        assert_eq!(
            ranking.results_list_envelope.total,
            crate::list_envelope::Total::AtLeast(3201)
        );
        assert!(ranking
            .results_list_envelope
            .causes
            .contains(&crate::list_envelope::Reason::Budget));

        let first_page = run_engine_ranking(
            "identifier-capped-first-page",
            &ctx,
            &root,
            "needle_symbol",
            "needle_symbol",
            true,
            Vec::new(),
            paging::parse_public_page_request(&serde_json::json!({"topK": 5})).unwrap(),
            extensions,
            &plan,
            None,
            None,
        )
        .unwrap();
        assert_eq!(first_page.results.len(), 5);
        for (index, result) in first_page.results.iter().enumerate() {
            assert_eq!(result.file, root.join(format!("needle_{index:04}.rs")));
            assert!(result.exact);
        }
    }

    struct BlockingLocalProvider {
        calls: Arc<AtomicUsize>,
        started: std::sync::mpsc::Sender<()>,
        gate: Arc<(Mutex<bool>, Condvar)>,
    }

    impl LocalEmbeddingProvider for BlockingLocalProvider {
        fn embed(&mut self, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let _ = self.started.send(());
            let (released, wake) = &*self.gate;
            let mut released = released
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while !*released {
                released = wake
                    .wait(released)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            Ok(vec![vec![0.1, 0.2, 0.3]; texts.len()])
        }
    }

    fn start_mock_embedding_server() -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind embedding server");
        let addr = listener.local_addr().expect("embedding server addr");
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept embedding request");
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut header_end = None;
            let mut content_length = 0usize;
            loop {
                let n = stream.read(&mut chunk).expect("read embedding request");
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if header_end.is_none() {
                    if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        for line in String::from_utf8_lossy(&buf[..pos + 4]).lines() {
                            if let Some(value) = line.strip_prefix("Content-Length:") {
                                content_length = value.trim().parse::<usize>().unwrap_or(0);
                            }
                        }
                    }
                }
                if let Some(end) = header_end {
                    if buf.len() >= end + content_length {
                        break;
                    }
                }
            }

            let body = r#"{"data":[{"embedding":[0.1,0.2,0.3],"index":0}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream
                .write_all(response.as_bytes())
                .expect("write embedding response");
        });

        (format!("http://{}", addr), handle)
    }

    #[test]
    fn embed_query_construction_error_leaves_slot_empty_for_retry() {
        let project = tempfile::tempdir().expect("create project dir");
        let ctx = crate::test_context(
            Box::new(TreeSitterProvider::new()),
            Config {
                project_root: Some(project.path().to_path_buf()),
                semantic: SemanticBackendConfig {
                    backend: SemanticBackend::OpenAiCompatible,
                    model: "test-embedding".to_string(),
                    base_url: None,
                    base_url_template: None,
                    api_key: None,
                    timeout_ms: 5_000,
                    query_timeout_ms: 3_000,
                    max_batch_size: 64,
                    max_files: 20_000,
                    ..Default::default()
                },
                ..Config::default()
            },
        );

        let err = embed_query("anything", &ctx).expect_err("construction should fail");
        assert!(
            err.contains("base_url is required"),
            "expected missing base_url construction error, got: {err}"
        );
        assert!(
            ctx.semantic_embedding_model().lock().is_none(),
            "failed model construction must not poison the lazy slot"
        );

        let (base_url, handle) = start_mock_embedding_server();
        ctx.update_config(|config| {
            config.semantic.base_url = Some(base_url);
        });

        let vector = embed_query("anything", &ctx).expect("retry should construct and embed");
        assert_eq!(vector, vec![0.1, 0.2, 0.3]);
        assert!(
            ctx.semantic_embedding_model().lock().is_some(),
            "successful retry should install the constructed model"
        );
        handle.join().expect("embedding server thread");
    }

    /// A context whose meaning plane is served for `semantic`, a fake
    /// Synapse whose model lane refuses embeddings. The project holds no file
    /// meaning search applies to (a `.txt` note), so the plane is complete
    /// once made; it is made without loading the model, since the fake
    /// serves one session and the query must have it. Returns the project,
    /// its storage and the context.
    /// The project, its storage, the context, and the guard that keeps
    /// meaning-search fills off the fake backend: hold the guard for the
    /// whole test. A fill round the query starts after it dropped would send
    /// its own embedding request, which the tests count and which can pause
    /// the lane before the query sees it.
    fn served_over_fake_synapse(
        mut semantic: SemanticBackendConfig,
    ) -> (tempfile::TempDir, tempfile::TempDir, AppContext, impl Drop) {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(project.path()).unwrap();
        std::fs::write(
            root.join("remix-panel.txt"),
            "// where remix panel mounted option switching handled\nexport const panel = true;\n",
        )
        .unwrap();
        let ctx = test_context(&root);
        semantic.route_project_root = Some(root.clone());
        ctx.update_config(|config| {
            config.semantic = semantic.clone();
            config.storage_dir = Some(storage.path().to_path_buf());
        });
        ctx.set_canonical_cache_root(root.clone());
        crate::semantic_admission::note_opened("data-layer-synapse-test", &root);
        let model_free =
            aft_engine::test_bridge::display_data::data_layer::meaning::fill_without_model_for_test(
                &root, 2,
            );
        wait_for_data_semantic(&ctx, |data| {
            data.serving().is_some_and(|meaning| meaning.complete())
        });
        (project, storage, ctx, model_free)
    }

    #[test]
    fn unregistered_synapse_meaning_search_returns_keyword_results_promptly() {
        use aft_engine::test_bridge::search_misc::rerank::synapse;
        let (_daemon, path, server) = synapse::fake_daemon(Vec::new(), false);
        let mut semantic = synapse::config(path);
        semantic.model.clear();
        semantic.timeout_ms = 25_000;
        semantic.query_timeout_ms = 30_000;
        let (_project, _storage, ctx, _model_free) = served_over_fake_synapse(semantic);
        let started = Instant::now();
        let response = response_value(handle_semantic_search(
            &semantic_request("where remix panel mounted option switching handled", 5),
            &ctx,
        ));
        let elapsed = started.elapsed();
        assert_eq!(response["success"], true, "{response}");
        assert_eq!(response["lexical_only_fallback"], true, "{response}");
        assert!(
            !response["results"].as_array().unwrap().is_empty(),
            "{response}"
        );
        let text = response["text"].as_str().unwrap();
        assert!(
            text.contains("Semantic search unavailable; returning lexical-only fallback results."),
            "{text}"
        );
        assert!(text.contains("not registered"), "{text}");
        assert!(
            elapsed < Duration::from_secs(2),
            "search waited for Synapse: {elapsed:?}"
        );
        assert!(server.join().unwrap().is_empty());
    }

    #[test]
    fn lane_paused_query_returns_lexical_results_with_approved_gap() {
        use aft_engine::test_bridge::search_misc::semantic::pause_test_support::*;
        aft_engine::test_bridge::search_misc::semantic::with_lane_pause_clock(START, |clock| {
            with_fake_synapse(clock.clone(), None, |semantic, requests| {
                let (_project, _storage, ctx, _model_free) = served_over_fake_synapse(semantic);
                let before = requests.lock().unwrap().len();
                let response = response_value(handle_semantic_search(
                    &semantic_request("where remix panel mounted option switching handled", 5),
                    &ctx,
                ));
                assert_eq!(response["success"], true, "{response}");
                assert_eq!(response["lexical_only_fallback"], true);
                assert!(
                    !response["results"].as_array().unwrap().is_empty(),
                    "{response}"
                );
                let text = response["text"].as_str().unwrap();
                assert!(text.contains("Semantic search unavailable: the embedding model is paused; using keyword search only."), "{text}");
                assert!(text.contains(
                    "Semantic search unavailable; returning lexical-only fallback results."
                ));
                assert!(text.contains("[semantic: unavailable]"));
                assert!(!text.contains("semantic.query_timeout_ms"));
                assert!(!text.contains("scheduled maintenance"));
                assert_eq!(clock.load(Ordering::SeqCst), START);
                assert_eq!(requests.lock().unwrap().len() - before, 2);
                let health = ctx.semantic_backend_health_snapshot();
                assert!(!health.available);
                assert_eq!(health.paused_until_ms, Some(START + PAUSE_MS));
                assert_eq!(health.last_error.as_deref(), Some("scheduled maintenance"));
                let status = ctx.build_status_snapshot();
                assert_eq!(status["semantic_index"]["state"], "paused", "{status}");
                assert_eq!(
                    status["semantic_index"]["paused_until_ms"],
                    START + PAUSE_MS
                );
            });
        });
    }

    #[test]
    fn query_refusals_only_say_paused_for_an_actual_pause() {
        use aft_engine::test_bridge::search_misc::semantic::pause_test_support::*;
        for (code, details, expected) in [
            ("engine_crashed", serde_json::json!({"reason":"device_memory_exhausted"}),
             "Semantic search unavailable: the graphics card has no memory left for the embedding model; using keyword search only. It works again when another program, such as a game, frees memory."),
            ("queue_full", serde_json::Value::Null,
             "Semantic search unavailable: the embedding model can't answer at the moment; using keyword search only."),
        ] {
            aft_engine::test_bridge::search_misc::semantic::with_lane_pause_clock(START, |clock| {
                with_fake_synapse_refusing(clock.clone(), u64::MAX, move |_| {
                    serde_json::json!({"code":code,"message":"embedding request refused","detail":{"class":"transient","details":details}})
                }, |semantic, _requests| {
                    let (_project, _storage, ctx, _model_free) = served_over_fake_synapse(semantic);
                    let response = response_value(handle_semantic_search(
                        &semantic_request("where remix panel mounted option switching handled", 5), &ctx,
                    ));
                    assert_eq!(response["lexical_only_fallback"], true, "{response}");
                    let text = response["text"].as_str().unwrap();
                    assert!(text.contains(expected), "{text}");
                    assert!(!text.contains("embedding model is paused"), "{text}");
                });
            });
        }
    }

    #[test]
    fn shape_compiling_query_falls_back_at_once_and_names_the_warm_up() {
        use aft_engine::test_bridge::search_misc::semantic::pause_test_support::*;
        aft_engine::test_bridge::search_misc::semantic::with_lane_pause_clock(START, |clock| {
            with_compiling_synapse(clock.clone(), 90_000, |semantic, requests| {
                let (_project, _storage, ctx, _model_free) = served_over_fake_synapse(semantic);
                let before = requests.lock().unwrap().len();
                let response = response_value(handle_semantic_search(
                    &semantic_request("where remix panel mounted option switching handled", 5),
                    &ctx,
                ));
                assert_eq!(response["success"], true, "{response}");
                assert_eq!(response["lexical_only_fallback"], true);
                assert!(
                    !response["results"].as_array().unwrap().is_empty(),
                    "{response}"
                );
                let text = response["text"].as_str().unwrap();
                assert!(text.contains("Semantic search unavailable: the embedding model is warming up (expected ready in about 2 min); using keyword search only."), "{text}");
                assert!(text.contains("[semantic: warming up]"), "{text}");
                assert!(!text.contains("[semantic: unavailable]"), "{text}");
                assert!(!text.contains("shape_compiling"), "{text}");
                // The query never waits for the compile.
                assert_eq!(clock.load(Ordering::SeqCst), START);
                assert_eq!(requests.lock().unwrap().len() - before, 2);
                let status = ctx.build_status_snapshot();
                assert_eq!(status["semantic_index"]["state"], "paused", "{status}");
                assert_eq!(status["semantic_index"]["paused_until_ms"], START + 90_000);
            });
        });
    }

    #[test]
    fn query_retries_after_a_cached_embedding_with_the_wrong_dimension() {
        struct WrongDimensionOnce(Arc<AtomicUsize>);
        impl aft_engine::test_bridge::search_misc::semantic::LocalEmbeddingProvider for WrongDimensionOnce {
            fn embed(&mut self, _texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
                let call = self.0.fetch_add(1, Ordering::SeqCst);
                Ok(vec![if call == 0 {
                    vec![1.0; 3]
                } else {
                    vec![1.0; 2]
                }])
            }
        }
        let project = tempfile::tempdir().unwrap();
        let ctx = test_context(project.path());
        let calls = Arc::new(AtomicUsize::new(0));
        *ctx.semantic_embedding_model().lock() = Some(
            aft_engine::test_bridge::search_misc::semantic::from_local_provider_for_test(
                Box::new(WrongDimensionOnce(calls.clone())),
                project.path().to_path_buf(),
            ),
        );

        let query = || embed_query_for_dimension("same query", &ctx, Some(2), None);
        assert!(query().unwrap_err().contains("returned 3, index expects 2"));
        assert_eq!(query().unwrap(), vec![1.0; 2]);
        assert_eq!(query().unwrap(), vec![1.0; 2]);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn blocked_local_query_times_out_falls_back_and_late_result_populates_cache() {
        let project = tempfile::tempdir().expect("create project dir");
        std::fs::write(
            project.path().join("remix-panel.ts"),
            "// where remix panel mounted option switching handled\nexport const panel = true;\n",
        )
        .expect("write lexical fallback fixture");
        let ctx = test_context(project.path());
        *ctx.semantic_index_status()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = SemanticIndexStatus::ready();
        *ctx.semantic_index()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(SemanticIndex::new(project.path().to_path_buf(), 3));

        let calls = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        *ctx.semantic_embedding_model().lock() = Some(from_local_provider_for_test(
            Box::new(BlockingLocalProvider {
                calls: Arc::clone(&calls),
                started: started_tx,
                gate: Arc::clone(&gate),
            }),
            project.path().to_path_buf(),
        ));

        let query = "where remix panel mounted option switching handled";
        let started_at = Instant::now();
        let timeout_response = with_query_budget_for_test(200, || {
            response_value(handle_semantic_search(&semantic_request(query, 5), &ctx))
        });
        // The gate holds the first inference until the test releases it, so a
        // request that waited on it would never return. The bound only needs
        // to tell that apart from a loaded runner's slow lexical fallback.
        assert!(
            started_at.elapsed() < Duration::from_secs(10),
            "local query timeout must bound the search request"
        );
        started_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("local embed call started");
        assert_eq!(timeout_response["success"], true);
        assert_eq!(timeout_response["lexical_only_fallback"], true);
        let timeout_text = timeout_response["text"]
            .as_str()
            .expect("timeout fallback text");
        assert!(timeout_text.contains("Meaning search timed out. Use exact search; if meaning search keeps timing out, ask the person to check the search service."));
        assert!(!timeout_text.contains("semantic.query_timeout_ms"));
        assert!(timeout_text.contains("[semantic: query embed timeout (200ms)]"));
        assert!(timeout_response["warnings"]
            .as_array()
            .expect("timeout warnings")
            .iter()
            .any(|warning| warning
                .as_str()
                .is_some_and(|warning| warning.contains("lexical-only fallback"))));

        let busy_request_id = "blocked-local-query-busy";
        let busy_started = Instant::now();
        let busy_response = with_query_budget_for_test(200, || {
            response_value(handle_semantic_search(
                &semantic_request_with_id(
                    busy_request_id,
                    "how remix panel option state changes",
                    5,
                ),
                &ctx,
            ))
        });
        // Queuing behind the held inference would end in the 200ms query
        // timeout, not the busy reply asserted below; the wall-clock bound is
        // loose so a loaded runner's lexical fallback cannot trip it.
        assert!(
            busy_started.elapsed() < Duration::from_secs(10),
            "a new query must not queue behind the late inference"
        );
        assert_eq!(busy_response["success"], true);
        assert_eq!(busy_response["lexical_only_fallback"], true);
        assert!(busy_response["text"]
            .as_str()
            .expect("busy fallback text")
            .contains("busy finishing an earlier inference"));
        // Counts are released when the request's attribution ends, so read the
        // ones the response captured while the request was still running.
        let busy_counts = &busy_response["structuredContent"]["search"];
        assert_eq!(busy_counts["embedding_calls"], 1, "{busy_counts}");
        assert_eq!(busy_counts["embedding_cache_hits"], 0, "{busy_counts}");
        assert_eq!(busy_counts["live_embed_calls"], 0, "{busy_counts}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let (released, wake) = &*gate;
        *released
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        wake.notify_all();
        let cache_deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let cache_len = ctx
                .semantic_embedding_model()
                .lock()
                .as_ref()
                .expect("installed local model")
                .query_embedding_cache_stats()
                .2;
            if cache_len == 1 {
                break;
            }
            assert!(
                Instant::now() < cache_deadline,
                "late local query vector did not reach the cache"
            );
            thread::sleep(Duration::from_millis(5));
        }

        let request_id = "local-query-late-cache-hit";
        let _counter = crate::search_b2::embed_counter::install(request_id);
        let cached_vector = with_query_budget_for_test(200, || embed_query(query, &ctx))
            .expect("identical query reads late vector from cache");
        assert_eq!(cached_vector, vec![0.1, 0.2, 0.3]);
        assert_eq!(
            crate::search_b2::embed_counter::read(request_id),
            crate::search_b2::embed_counter::EmbedCounts {
                requested: 0,
                cache_hits: 1,
                live_calls: 0,
            }
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    fn set_embedding_gate(gate: &(Mutex<bool>, Condvar), open: bool) {
        let (released, wake) = gate;
        *released
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = open;
        wake.notify_all();
    }

    /// A context whose query model is a local provider that blocks while the
    /// gate is closed, with its call count and a channel that hears each call
    /// start.
    fn context_with_gated_local_model(
        project: &Path,
        gate: &Arc<(Mutex<bool>, Condvar)>,
    ) -> (AppContext, Arc<AtomicUsize>, std::sync::mpsc::Receiver<()>) {
        let ctx = test_context(project);
        let calls = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        *ctx.semantic_embedding_model().lock() = Some(from_local_provider_for_test(
            Box::new(BlockingLocalProvider {
                calls: Arc::clone(&calls),
                started: started_tx,
                gate: Arc::clone(gate),
            }),
            project.to_path_buf(),
        ));
        (ctx, calls, started_rx)
    }

    /// A query whose vector is cached answers while another query's
    /// embedding is still running: the backend round trip does not hold the
    /// context's model mutex.
    #[test]
    fn cached_query_vector_returns_while_another_query_embeds() {
        let project = tempfile::tempdir().expect("create project dir");
        let gate = Arc::new((Mutex::new(true), Condvar::new()));
        let (ctx, calls, started) = context_with_gated_local_model(project.path(), &gate);
        let cached = embed_query("where cached vectors live", &ctx).expect("warm the cache");
        started
            .recv_timeout(Duration::from_secs(30))
            .expect("warming embedding ran");
        set_embedding_gate(&gate, false);

        let (hit, slow) = thread::scope(|scope| {
            let slow = scope.spawn(|| {
                with_query_budget_for_test(60_000, || {
                    embed_query("how slow embeddings are handled", &ctx)
                })
            });
            started
                .recv_timeout(Duration::from_secs(30))
                .expect("second embedding started");
            let (hit_tx, hit_rx) = std::sync::mpsc::channel();
            let ctx = &ctx;
            scope.spawn(move || {
                let _ = hit_tx.send(embed_query("where cached vectors live", ctx));
            });
            // The gate is still closed: the slow query is inside the provider.
            let hit = hit_rx.recv_timeout(Duration::from_secs(30));
            set_embedding_gate(&gate, true);
            (hit, slow.join().expect("slow query thread"))
        });

        let hit = hit.expect("a cached query must not wait for another query's embedding");
        assert_eq!(hit.expect("cached query vector"), cached);
        slow.expect("slow query embeds once the gate opens");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// Two searches that miss the cache with the same query text ask the
    /// backend once: the second waits for the first and reads its vector.
    #[test]
    fn concurrent_misses_for_one_query_text_embed_once() {
        let project = tempfile::tempdir().expect("create project dir");
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (ctx, calls, started) = context_with_gated_local_model(project.path(), &gate);
        let query = "how one query text is embedded once";

        let (first, second) = thread::scope(|scope| {
            let first =
                scope.spawn(|| with_query_budget_for_test(60_000, || embed_query(query, &ctx)));
            started
                .recv_timeout(Duration::from_secs(30))
                .expect("first embedding started");
            let second =
                scope.spawn(|| with_query_budget_for_test(60_000, || embed_query(query, &ctx)));
            // Let the second request reach its wait before the first ends;
            // arriving later would only make it a plain cache hit.
            thread::sleep(Duration::from_millis(200));
            set_embedding_gate(&gate, true);
            (
                first.join().expect("first query thread"),
                second.join().expect("second query thread"),
            )
        });

        let first = first.expect("first query vector");
        assert_eq!(second.expect("second query vector"), first);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// A folder for the path-lookup lane: files a token names at several
    /// depths, beside copies the project walk never lists (ignored by
    /// `.gitignore` or `.aftignore`, in skipped folders, OS metadata files,
    /// symlinks), test files, and hidden folders the walk does list. Returns
    /// the folder and a context whose index-store checkout of it serves text.
    fn path_lookup_fixture() -> (tempfile::TempDir, PathBuf, AppContext) {
        let project = tempfile::tempdir().expect("create project dir");
        let root = std::fs::canonicalize(project.path()).expect("canonical root");
        let files = [
            (".gitignore", "ignored/\n*.log\n"),
            (".aftignore", "secret/\n"),
            ("Cargo.toml", "[package]\nname = \"fixture\"\n"),
            ("notes.md", "# notes\n"),
            ("subc_format.rs", "pub fn top() {}\n"),
            ("src/a/subc_format.rs", "pub fn a() {}\n"),
            ("src/b/subc_format.rs", "pub fn b() {}\n"),
            ("src/b/deep/nested/subc_format.rs", "pub fn nested() {}\n"),
            ("src/b/my_subc_format.rs", "pub fn suffix() {}\n"),
            ("src/subc_format_test.rs", "#[test] fn t() {}\n"),
            ("tests/subc_format.rs", "#[test] fn t() {}\n"),
            (".config/subc_format.rs", "pub fn hidden() {}\n"),
            ("ignored/subc_format.rs", "pub fn ignored() {}\n"),
            ("secret/subc_format.rs", "pub fn secret() {}\n"),
            ("node_modules/pkg/subc_format.rs", "pub fn dep() {}\n"),
            ("target/debug/subc_format.rs", "pub fn built() {}\n"),
            ("dist/subc_format.rs", "pub fn dist() {}\n"),
            ("src/._subc_format.rs", "resource fork\n"),
            ("src/ehthumbs.db", "thumbs\n"),
            ("build.log", "log line\n"),
        ];
        for (path, text) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
            std::fs::write(&path, text).expect("write fixture file");
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            root.join("src/a/subc_format.rs"),
            root.join("src/linked_subc_format.rs"),
        )
        .expect("symlink fixture file");
        let ctx = test_context(&root);
        ctx.set_canonical_cache_root(root.clone());
        aft_engine::test_bridge::display_data::surfaces::serve_text_index_for_test(&ctx);
        (project, root, ctx)
    }

    /// The path-lookup lane answered from the index store's path list lists
    /// the same files, in the same order, as the project walk it replaces:
    /// names and suffixes at any depth, with the walk's ignore rules, skipped
    /// folders, exclusions and the test-file filter applied.
    #[test]
    fn path_lookup_from_the_view_matches_the_project_walk() {
        let (_project, root, ctx) = path_lookup_fixture();
        let text = crate::commands::data_search::DataText::ready(&ctx)
            .expect("the checkout's text plane serves");
        let token_sets: [&[&str]; 9] = [
            &["subc_format.rs"],
            &["b/subc_format.rs"],
            &["format.rs"],
            &["subc_format_test.rs"],
            &["build.log"],
            &["._subc_format.rs", "ehthumbs.db"],
            &["linked_subc_format.rs"],
            &["Cargo.toml", "notes.md", ".gitignore"],
            &["src\\b\\deep\\nested\\subc_format.rs"],
        ];
        for include_tests in [false, true] {
            let filter = |path: &Path| path_allowed_by_include_tests(path, &root, include_tests);
            for tokens in token_sets {
                let walked = path_lookup_paths(&ctx, None, &root, tokens, &filter);
                let listed = with_watcher_live_for_test(true, || {
                    path_lookup_paths(&ctx, Some(&text), &root, tokens, &filter)
                });
                assert_eq!(
                    listed, walked,
                    "tokens {tokens:?}, include_tests {include_tests}"
                );
            }
        }
        // The comparison above is not vacuous: the walk found nested files
        // and left out every ignored, skipped and excluded copy.
        let all = |path: &Path| path_allowed_by_include_tests(path, &root, true);
        let mut found = with_watcher_live_for_test(true, || {
            path_lookup_paths(&ctx, Some(&text), &root, &["subc_format.rs"], &all)
        })
        .into_iter()
        .map(|path| {
            path.strip_prefix(&root)
                .expect("under the root")
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect::<Vec<_>>();
        found.sort();
        assert_eq!(
            found,
            [
                ".config/subc_format.rs",
                "src/a/subc_format.rs",
                "src/b/deep/nested/subc_format.rs",
                "src/b/my_subc_format.rs",
                "src/b/subc_format.rs",
                "subc_format.rs",
                "tests/subc_format.rs",
            ]
        );
    }

    /// With a current view of the root (its file watcher running), the
    /// path-lookup lane reads the view's path list and walks no folder.
    /// Without a watcher, or without a view, it walks.
    #[test]
    fn path_lookup_walks_no_folder_when_a_current_view_exists() {
        let (_project, root, ctx) = path_lookup_fixture();
        let text = crate::commands::data_search::DataText::ready(&ctx)
            .expect("the checkout's text plane serves");
        let filter = |path: &Path| path_allowed_by_include_tests(path, &root, true);
        let lookup = |live: bool, text: Option<&crate::commands::data_search::DataText>| {
            crate::search_hot_path_measurements::reset();
            let found = with_watcher_live_for_test(live, || {
                path_lookup_paths(&ctx, text, &root, &["subc_format.rs"], &filter)
            });
            (
                found,
                crate::search_hot_path_measurements::counts().project_walks,
            )
        };

        let (listed, walks) = lookup(true, Some(&text));
        assert_eq!(walks, 0);
        assert!(!listed.is_empty());
        let (without_watcher, walks) = lookup(false, Some(&text));
        assert_eq!(walks, 1);
        assert_eq!(without_watcher, listed);
        let (without_view, walks) = lookup(true, None);
        assert_eq!(walks, 1);
        assert_eq!(without_view, listed);
    }

    #[test]
    fn scoped_path_lookup_finds_new_files_when_the_watcher_is_unavailable() {
        let (_project, root, ctx) = path_lookup_fixture();
        let text = crate::commands::data_search::DataText::ready(&ctx)
            .expect("the checkout's text plane serves");
        let folder = crate::path_identity::normalize_path(&root.join("src/a"));
        let _scope = folder_scope::enter(
            Some(folder_scope::Scope::Folder(folder.clone().into())),
            true,
        );
        let filename = "after_publication.rs";
        let lookup = |live| {
            with_watcher_live_for_test(live, || {
                path_lookup_paths(&ctx, Some(&text), &root, &[filename], &|_| true)
                    .into_iter()
                    .map(|path| crate::path_identity::normalize_path(&path))
                    .collect::<Vec<_>>()
            })
        };

        let inside = folder.join(filename);
        std::fs::write(&inside, "pub fn new_inside() {}\n").unwrap();
        std::fs::write(
            root.join("src/b").join(filename),
            "pub fn new_outside() {}\n",
        )
        .unwrap();
        assert!(
            lookup(true).is_empty(),
            "the published view predates the writes"
        );
        assert_eq!(lookup(false), [inside]);
    }

    #[test]
    fn classify_embed_query_error_names_timeout_budget_and_knob() {
        // A query-embedding timeout carries the budget that fired. The
        // classified detail must name the mechanism, the budget value, and the
        // knob that raises it — and the footer reason must carry the budget so
        // the agent sees the cause in the status line, not just the body.
        let timeout_error = format!(
            "failed to embed query: {}openai compatible request failed: operation timed out",
            aft_engine::test_bridge::search_misc::semantic::query_embedding_timeout_marker(3_000)
        );
        let classified = classify_embed_query_error(&timeout_error);
        assert_eq!(classified.detail, "Meaning search timed out. Use exact search; if meaning search keeps timing out, ask the person to check the search service.");
        assert_eq!(classified.footer_reason, "query embed timeout (3000ms)");
        assert!(matches!(
            classified.footer_reason,
            std::borrow::Cow::Owned(_)
        ));
    }

    #[test]
    fn classify_embed_query_error_non_timeout_keeps_current_shape() {
        // A non-timeout failure (HTTP 4xx, connection refused, dimension
        // mismatch) must NOT claim a timeout. It keeps the current message
        // shape and the plain "unavailable" footer reason.
        for non_timeout in [
            "failed to embed query: openai compatible request failed (HTTP 401): Unauthorized",
            "failed to embed query: openai compatible request failed: connection refused",
            "semantic embedding dimension mismatch: query backend returned 768, index expects 384",
        ] {
            let classified = classify_embed_query_error(non_timeout);
            assert!(
                !classified.detail.contains("timed out"),
                "non-timeout must not claim timeout: {}",
                classified.detail
            );
            assert!(
                !classified.detail.contains("query_timeout_ms"),
                "non-timeout must not name the knob: {}",
                classified.detail
            );
            assert_eq!(classified.footer_reason, "unavailable");
            assert!(
                classified
                    .detail
                    .starts_with("Semantic search unavailable: "),
                "non-timeout keeps current message shape: {}",
                classified.detail
            );
        }
    }

    #[test]
    fn short_nl_concept_routes_to_hybrid_when_lexical_ready() {
        // "parse imports" classifies as a two-word lowercase NL concept, but it
        // is a literal code phrase the trigram lane can hit. With lexical ready
        // it must route to Hybrid (run the lexical lane), not pure Semantic.
        let shape = query_shape::classify("parse imports");
        assert_eq!(shape.kind, QueryKind::NaturalLanguage);
        let mut warnings = Vec::new();
        let mode = choose_mode("parse imports", &shape, true, false, &mut warnings);
        assert_eq!(mode, SearchMode::Hybrid);
    }

    #[test]
    fn long_nl_phrase_runs_both_ready_lanes() {
        let q = "how does the bridge resolve the binary";
        let shape = query_shape::classify(q);
        assert_eq!(shape.kind, QueryKind::NaturalLanguage);
        let mut warnings = Vec::new();
        let mode = choose_mode(q, &shape, true, false, &mut warnings);
        assert_eq!(mode, SearchMode::Hybrid);
        assert!(warnings.is_empty());
    }

    #[test]
    fn long_nl_phrase_discloses_semantic_only_when_lexical_is_unavailable() {
        let q = "how does the bridge resolve the binary";
        let shape = query_shape::classify(q);
        let mut warnings = Vec::new();
        let mode = choose_mode(q, &shape, false, false, &mut warnings);
        assert_eq!(mode, SearchMode::Semantic);
        assert_eq!(
            warnings,
            ["Lexical trigram index is unavailable; using semantic search only."]
        );
    }

    #[test]
    fn short_nl_extracts_lexical_tokens() {
        // The short-NL Hybrid path needs tokens; extract_tokens returns none for
        // NL, so collect_lexical_files uses the short-NL extractor.
        let tokens = query_shape::extract_short_nl_lexical_tokens("parse imports");
        assert_eq!(tokens, vec!["parse".to_string(), "imports".to_string()]);
        // Sub-3-char words are dropped (trigram floor).
        let tokens2 = query_shape::extract_short_nl_lexical_tokens("go to");
        assert!(tokens2.is_empty());
    }

    #[test]
    fn long_nl_lexical_tokens_drop_stopwords_and_normalize_punctuation() {
        let shape = query_shape::classify("not wired into the built-in browser tool yet");
        assert_eq!(
            query_shape::extract_lexical_tokens(
                "not wired into the built-in browser tool yet",
                &shape,
            ),
            ["wired", "built", "browser", "tool", "yet"]
        );
    }

    #[test]
    fn exact_tiers_normalize_phrases_and_bound_token_windows() {
        let project = tempfile::tempdir().expect("create project dir");
        let phrase = project.path().join("phrase.rs");
        let window = project.path().join("window.rs");
        let scattered = project.path().join("scattered.rs");
        fs::write(&phrase, "// ALPHA   beta gamma\n").expect("write phrase fixture");
        fs::write(&window, "// gamma\n// alpha\n// beta\n").expect("write window fixture");
        fs::write(
            &scattered,
            "// gamma\n// filler\n// filler\n// alpha\n// beta\n",
        )
        .expect("write scattered fixture");
        let tokens = query_shape::extract_content_tokens("alpha beta gamma");

        assert_eq!(
            lexical_candidate_exactness(&phrase, "alpha beta gamma", &tokens),
            (true, 1, Some(1))
        );
        assert_eq!(
            lexical_candidate_exactness(&window, "alpha beta gamma", &tokens),
            (true, 0, Some(3))
        );
        assert_eq!(
            lexical_candidate_exactness(&scattered, "alpha beta gamma", &tokens),
            (false, 0, None)
        );
    }

    /// Install a ready trigram index over one source file and put the semantic
    /// lane in `status`, for the disclosure tests below.
    fn lexical_ready_context_with_semantic(
        project: &Path,
        status: SemanticIndexStatus,
    ) -> AppContext {
        let source_file = project.join("src/lib.rs");
        std::fs::create_dir_all(source_file.parent().expect("source parent"))
            .expect("create source dir");
        let source = "pub fn needle_symbol() -> bool { true }\n";
        std::fs::write(&source_file, source).expect("write source file");
        let ctx = test_context(project);
        ctx.set_canonical_cache_root(project.to_path_buf());
        aft_engine::test_bridge::display_data::surfaces::serve_text_index_for_test(&ctx);
        *ctx.semantic_index_status()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = status;
        ctx
    }

    fn building(stage: &str) -> SemanticIndexStatus {
        SemanticIndexStatus::Building {
            stage: stage.to_string(),
            files: None,
            entries_done: None,
            entries_total: None,
        }
    }

    #[test]
    fn building_status_with_a_persisted_index_is_called_rebuilding() {
        let project = tempfile::tempdir().expect("create project dir");
        let storage = tempfile::tempdir().expect("create storage dir");
        let ctx = lexical_ready_context_with_semantic(project.path(), building("embedding"));
        ctx.update_config(|config| config.storage_dir = Some(storage.path().to_path_buf()));
        let key = ctx.memoized_artifact_cache_key(project.path());
        let artifact_dir = storage.path().join("semantic").join(key);
        std::fs::create_dir_all(&artifact_dir).expect("artifact dir");
        std::fs::write(artifact_dir.join("semantic.bin"), b"earlier build").expect("artifact");

        let response = response_value(handle_semantic_search(
            &semantic_request("needle_symbol", 5),
            &ctx,
        ));
        let text = response["text"].as_str().expect("text");
        assert!(
            text.starts_with("Semantic index is rebuilding; lexical fallback results follow."),
            "{text}"
        );
    }

    /// A context over `project` whose root is open in a session, so the data
    /// layer's meaning plane serves its semantic search, with its own storage
    /// and a ready trigram index. Today's semantic status is left `ready`,
    /// so an answer that discloses a failure can only have it from the plane.
    fn data_layer_context(project: &Path, storage: &Path) -> (PathBuf, AppContext) {
        let root = std::fs::canonicalize(project).expect("canonical root");
        let source_file = root.join("src/lib.rs");
        std::fs::create_dir_all(source_file.parent().expect("source parent"))
            .expect("create source dir");
        std::fs::write(&source_file, "pub fn needle_symbol() -> bool { true }\n")
            .expect("write source file");
        let ctx = test_context(&root);
        // The storage folder is set before the checkout binds: a checkout
        // keeps the folder it bound with, and the meaning plane looks for the
        // ONNX Runtime and its install lock there.
        ctx.update_config(|config| config.storage_dir = Some(storage.to_path_buf()));
        ctx.set_canonical_cache_root(root.clone());
        aft_engine::test_bridge::display_data::surfaces::serve_text_index_for_test(&ctx);
        *ctx.semantic_index_status()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = SemanticIndexStatus::ready();
        crate::semantic_admission::note_opened("data-layer-semantic-test", &root);
        (root, ctx)
    }

    /// Asks the data layer's meaning plane of `ctx` (binding its checkout and
    /// starting its fill) until `done` holds for how it stands.
    fn wait_for_data_semantic(
        ctx: &AppContext,
        done: impl Fn(&crate::commands::data_search::DataSemantic) -> bool,
    ) -> crate::commands::data_search::DataSemantic {
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        loop {
            if let Some(found) =
                crate::commands::data_search::DataSemantic::current(ctx).filter(|data| done(data))
            {
                return found;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the meaning plane never reached the state: {:?}",
                crate::commands::data_search::DataSemantic::current(ctx)
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn subfolder_scope_fixture(root: &Path, git: bool) -> PathBuf {
        let root = std::fs::canonicalize(root).expect("canonical root");
        if git {
            assert!(std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&root)
                .status()
                .expect("git init")
                .success());
        }
        for directory in [
            "a",
            "b",
            "c",
            "scope-sibling",
            "scope/one",
            "scope/two",
            "scope/three",
        ] {
            std::fs::create_dir_all(root.join(directory)).unwrap();
            std::fs::write(
                root.join(directory).join("scope_fixture.rs"),
                "// Workers remove jobs in priority order.\npub fn scope_marker() {}\n",
            )
            .unwrap();
        }
        std::fs::create_dir(root.join("empty")).unwrap();
        root
    }

    fn subfolder_scope_search(ctx: &AppContext, params: serde_json::Value) -> serde_json::Value {
        let mut req = semantic_request_with_id("subfolder-scope-test", "", 2);
        req.params = params;
        response_value(handle_semantic_search(&req, ctx))
    }

    fn subfolder_scope_paths(reply: &serde_json::Value) -> Vec<PathBuf> {
        assert_eq!(reply["success"], true, "{reply}");
        reply["results"]
            .as_array()
            .expect("results")
            .iter()
            .map(|row| PathBuf::from(row["file"].as_str().expect("file")))
            .collect()
    }

    fn assert_subfolder_scope_page(reply: &serde_json::Value, root: &Path, count: usize) {
        let paths = subfolder_scope_paths(reply);
        assert_eq!(paths.len(), count, "{reply}");
        let folder = crate::path_identity::normalize_path(&root.join("scope"));
        assert!(
            paths
                .iter()
                .all(|path| crate::path_identity::normalize_path(path).starts_with(&folder)),
            "{reply}"
        );
        assert!(reply.get("external_root").is_none(), "{reply}");
    }

    #[test]
    fn subfolder_scope_exact_pattern_split_regex_and_filename() {
        let project = tempfile::tempdir().unwrap();
        let root = subfolder_scope_fixture(project.path(), true);
        let ctx = test_context(&root);
        aft_engine::test_bridge::display_data::surfaces::serve_text_index_for_test(&ctx);
        for (params, route, lane) in [
            (
                serde_json::json!({"query": "scope_marker"}),
                None,
                Some("exact"),
            ),
            (
                serde_json::json!({"pattern": "scope_marker"}),
                Some("regex"),
                None,
            ),
            (
                serde_json::json!({"query": "scope_marker", "pattern": "scope_marker"}),
                Some("split"),
                Some("pattern_definition"),
            ),
            (
                serde_json::json!({"query": "^pub fn scope_marke[r]"}),
                Some("regex"),
                None,
            ),
            (
                serde_json::json!({"query": "scope_fixture.rs"}),
                None,
                Some("path_lookup"),
            ),
        ] {
            let mut params = params;
            params["topK"] = serde_json::json!(2);
            let full = subfolder_scope_search(&ctx, params.clone());
            assert_eq!(subfolder_scope_paths(&full).len(), 2, "{full}");
            params["path"] = serde_json::json!("scope");
            let filtered = subfolder_scope_search(&ctx, params);
            if let Some(route) = route {
                assert_eq!(filtered["interpreted_as"], route, "{filtered}");
            }
            if let Some(lane) = lane {
                assert!(
                    filtered["structuredContent"]["plan"]["selected_lanes"]
                        .as_array()
                        .unwrap()
                        .contains(&serde_json::json!(lane)),
                    "{filtered}"
                );
            }
            assert_subfolder_scope_page(&filtered, &root, 2);
        }
    }

    #[test]
    fn file_scope_keeps_only_the_requested_file() {
        for git in [true, false] {
            let project = tempfile::tempdir().unwrap();
            let root = subfolder_scope_fixture(project.path(), git);
            let ctx = test_context(&root);
            let file = Path::new("scope/one/scope_fixture.rs");
            for indexed in [false, true] {
                if indexed {
                    aft_engine::test_bridge::display_data::surfaces::serve_text_index_for_test(
                        &ctx,
                    );
                }
                for mut params in [
                    serde_json::json!({"pattern": "scope_marker"}),
                    serde_json::json!({"query": "scope_marker"}),
                    serde_json::json!({"query": "scope_marker", "pattern": "scope_marker"}),
                    serde_json::json!({"query": "scope_fixture.rs"}),
                ] {
                    // The explicit pattern route has a bounded scan without an index.
                    if !indexed && params.get("query").is_some() {
                        continue;
                    }
                    params["path"] = serde_json::json!(if indexed {
                        root.join(file)
                    } else {
                        file.into()
                    });
                    let reply = subfolder_scope_search(&ctx, params);
                    let paths = subfolder_scope_paths(&reply);
                    let expected = crate::path_identity::normalize_path(&root.join(file));
                    assert!(
                        !paths.is_empty()
                            && paths.iter().all(|path| {
                                crate::path_identity::normalize_path(path) == expected
                            }),
                        "git={git}, indexed={indexed}: expected only {expected:?}; got {paths:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn subfolder_scope_plain_workspace_pages_and_empty_results() {
        let project = tempfile::tempdir().unwrap();
        let root = subfolder_scope_fixture(project.path(), false);
        let ctx = test_context(&root);
        aft_engine::test_bridge::display_data::surfaces::serve_text_index_for_test(&ctx);
        let first = subfolder_scope_search(
            &ctx,
            serde_json::json!({
                "pattern": "scope_marker", "path": root.join("scope"), "topK": 2,
            }),
        );
        assert_subfolder_scope_page(&first, &root, 2);
        let next = subfolder_scope_search(
            &ctx,
            serde_json::json!({
                "pattern": "scope_marker", "path": "scope", "topK": 2, "offset": 2,
            }),
        );
        assert_subfolder_scope_page(&next, &root, 1);
        assert!(!subfolder_scope_paths(&first).contains(&subfolder_scope_paths(&next)[0]));
        let empty = subfolder_scope_search(
            &ctx,
            serde_json::json!({
                "pattern": "scope_marker", "path": "empty", "topK": 2,
            }),
        );
        assert_subfolder_scope_page(&empty, &root, 0);
        assert!(
            empty["text"]
                .as_str()
                .unwrap()
                .contains("[pattern: no match]"),
            "{empty}"
        );
    }

    #[test]
    fn subfolder_scope_leaves_project_root_and_external_roots_unchanged() {
        let project = tempfile::tempdir().unwrap();
        let root = subfolder_scope_fixture(project.path(), true);
        let external = tempfile::tempdir().unwrap();
        let external = subfolder_scope_fixture(external.path(), false);
        let ctx = test_context(&root);
        aft_engine::test_bridge::display_data::surfaces::serve_text_index_for_test(&ctx);
        let baseline = subfolder_scope_search(&ctx, serde_json::json!({"pattern": "scope_marker"}));
        let paths = subfolder_scope_paths(&baseline);
        assert_eq!(paths.len(), 7, "{baseline}");
        let reply = subfolder_scope_search(
            &ctx,
            serde_json::json!({"pattern": "scope_marker", "path": root}),
        );
        assert_eq!(subfolder_scope_paths(&reply), paths, "{reply}");
        let external_scope = external.join("scope");
        let reply = subfolder_scope_search(
            &ctx,
            serde_json::json!({
                "pattern": "scope_marker", "path": external_scope,
            }),
        );
        // The fixture's canonical path can include a Windows verbatim prefix;
        // the reply reports the normalized external root.
        assert_eq!(
            reply["external_root"],
            serde_json::json!(crate::path_identity::normalize_path(&external_scope)),
            "{reply}"
        );
        assert_eq!(subfolder_scope_paths(&reply).len(), 3, "{reply}");
        let file = external_scope.join("one/scope_fixture.rs");
        let reply = subfolder_scope_search(
            &ctx,
            serde_json::json!({"pattern": "scope_marker", "path": file}),
        );
        let paths = subfolder_scope_paths(&reply);
        assert_eq!(paths.len(), 1, "{reply}");
        assert_eq!(
            crate::path_identity::normalize_path(&paths[0]),
            crate::path_identity::normalize_path(&file),
            "{reply}"
        );
    }

    #[test]
    fn file_scope_external_unindexed_searches_the_named_file_without_walking() {
        use aft_engine::test_bridge::search_misc::grep_executor::{
            with_before_directory_walk_for_test, with_walk_limit,
        };

        let project = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let root = subfolder_scope_fixture(external.path(), true);
        std::fs::write(root.join(".gitignore"), "/scope/two/\n").unwrap();
        let test_file = root.join("scope/three/scope_fixture_test.rs");
        std::fs::copy(root.join("scope/one/scope_fixture.rs"), &test_file).unwrap();
        let ctx = test_context(project.path());

        for file in [
            root.join("scope/one/scope_fixture.rs"),
            root.join("scope/two/scope_fixture.rs"),
            test_file,
        ] {
            for mut params in [
                serde_json::json!({"pattern": "scope_marke[r]"}),
                serde_json::json!({"query": "scope_marker"}),
                serde_json::json!({"query": "remove jobs in priority order"}),
                serde_json::json!({"query": "scope_marker", "pattern": "scope_marke[r]"}),
            ] {
                params["path"] = serde_json::json!(file);
                let has_pattern = params.get("pattern").is_some();
                let split = has_pattern && params.get("query").is_some();
                let reply = crate::tools_test_support::with_generous_scan_budgets(|| {
                    with_walk_limit(0, || {
                        with_before_directory_walk_for_test(
                            || panic!("a named file must not start a directory walk"),
                            || subfolder_scope_search(&ctx, params),
                        )
                    })
                });
                let paths = subfolder_scope_paths(&reply);
                let expected = crate::path_identity::normalize_path(&file);
                assert!(
                    !paths.is_empty()
                        && paths
                            .iter()
                            .all(|path| crate::path_identity::normalize_path(path) == expected),
                    "{reply}"
                );
                let display = aft_base::windows_path::display_path_text(&file);
                if has_pattern {
                    assert_eq!(reply["unindexed_scan"]["files_examined"], 1, "{reply}");
                    assert_eq!(reply["unindexed_scan"]["pattern_complete"], true, "{reply}");
                    if split {
                        assert_eq!(reply["unindexed_scan"]["query_files_ranked"], 1, "{reply}");
                    }
                    assert!(
                        reply["text"]
                            .as_str()
                            .unwrap()
                            .contains(&format!("No AFT index is available for {display}.")),
                        "{reply}"
                    );
                } else {
                    assert_eq!(reply["semantic_status"], "external_unindexed", "{reply}");
                    assert!(
                        reply["warnings"][0]
                            .as_str()
                            .unwrap()
                            .starts_with(&format!("No AFT index exists for {display} ")),
                        "{reply}"
                    );
                }
            }
        }
    }

    #[test]
    fn file_scope_external_unindexed_keeps_the_named_file_read_denial() {
        let project = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let root = subfolder_scope_fixture(external.path(), true);
        let file = root.join("scope/one/scope_fixture.rs");
        let ctx = test_context(project.path());
        ctx.update_config(|config| config.sandbox.read_deny = vec![file.clone()]);

        for mut params in [
            serde_json::json!({"pattern": "scope_marker"}),
            serde_json::json!({"query": "scope_marker"}),
        ] {
            params["path"] = serde_json::json!(file);
            let reply = subfolder_scope_search(&ctx, params);
            assert_eq!(reply["success"], false, "{reply}");
            assert_eq!(reply["code"], "denied_floor", "{reply}");
            assert!(reply.get("results").is_none(), "{reply}");
        }
    }

    #[test]
    fn subfolder_scope_applies_to_published_external_index() {
        let projects = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let external = projects.path().join("external");
        let session = projects.path().join("caller/project");
        std::fs::create_dir(&external).unwrap();
        std::fs::create_dir_all(&session).unwrap();
        let root = subfolder_scope_fixture(&external, true);
        let context = |root: &Path| {
            let ctx = test_context(root);
            ctx.update_config(|config| {
                config.storage_dir = Some(storage.path().to_path_buf());
                config.indexes.semantic = false;
                config.file_access.outside_project = aft_base::config::OutsideProject::Ask;
            });
            ctx
        };
        let indexed = context(&root);
        aft_engine::test_bridge::display_data::surfaces::serve_text_index_for_test(&indexed);
        let ctx = context(&session);
        let folder = crate::path_identity::normalize_path(&root.join("scope"));

        for mut params in [
            serde_json::json!({"pattern": "scope_marker"}),
            serde_json::json!({"query": "scope_marker"}),
            serde_json::json!({"query": "scope_marker", "pattern": "scope_marker"}),
        ] {
            params["path"] = serde_json::json!("../../external/scope");
            params["topK"] = serde_json::json!(3);
            let reply = subfolder_scope_search(&ctx, params);
            assert!(reply.get("unindexed_scan").is_none(), "{reply}");
            assert_ne!(reply["semantic_status"], "external_unindexed", "{reply}");
            assert_eq!(reply["external_root"], serde_json::json!(root), "{reply}");
            let files = subfolder_scope_paths(&reply);
            assert_eq!(files.len(), 3, "{reply}");
            assert!(
                files
                    .iter()
                    .all(|file| crate::path_identity::normalize_path(file).starts_with(&folder)),
                "{reply}"
            );
        }
    }

    #[test]
    fn subfolder_scope_ready_meaning_index_supplies_a_full_page() {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let root = subfolder_scope_fixture(project.path(), true);
        let (root, ctx) = data_layer_context(&root, storage.path());
        let _fill =
            aft_engine::test_bridge::display_data::meaning::fill_with_constant_vectors_for_test(
                &root, 2,
            );
        wait_for_data_semantic(&ctx, |data| {
            data.serving()
                .is_some_and(|meaning| meaning.coverage().pending.is_empty())
        });
        let query = "how does the scheduler drain the queue";
        let reply = with_precomputed_query_vector(query, vec![1.0, 0.0], || {
            subfolder_scope_search(
                &ctx,
                serde_json::json!({
                    "query": query, "path": "scope", "topK": 2,
                }),
            )
        });
        assert_eq!(reply["semantic_status"], "ready", "{reply}");
        assert!(
            reply["structuredContent"]["plan"]["selected_lanes"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("semantic")),
            "{reply}"
        );
        assert_subfolder_scope_page(&reply, &root, 2);
        assert!(
            reply["results"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["semantic_score"].is_number()),
            "{reply}"
        );
    }

    #[test]
    fn subfolder_scope_during_semantic_indexing_keeps_lexical_fallback_labels() {
        let project = tempfile::tempdir().unwrap();
        let root = subfolder_scope_fixture(project.path(), true);
        let ctx = lexical_ready_context_with_semantic(&root, building("embedding"));
        let mut params = serde_json::json!({"query": "scope_marker", "topK": 2});
        let unscoped = subfolder_scope_search(&ctx, params.clone());
        params["path"] = serde_json::json!("scope");
        let scoped = subfolder_scope_search(&ctx, params);
        assert_subfolder_scope_page(&scoped, &root, 2);
        assert_eq!(scoped["complete"], false, "{scoped}");
        for key in ["status", "semantic_status", "complete", "fully_degraded"] {
            assert_eq!(scoped[key], unscoped[key], "{key}: {scoped}");
        }
        assert!(
            scoped["text"]
                .as_str()
                .unwrap()
                .contains("lexical fallback"),
            "{scoped}"
        );
    }

    /// A file past `semantic.max_files` has no vectors, so the search cannot
    /// find it. Once every admitted file is embedded the reply still names
    /// that gap instead of reading as complete.
    #[test]
    fn files_past_semantic_max_files_are_a_named_gap() {
        let project = tempfile::tempdir().expect("create project dir");
        let storage = tempfile::tempdir().expect("create storage dir");
        std::fs::create_dir_all(project.path().join("src")).unwrap();
        std::fs::write(
            project.path().join("src/other.rs"),
            "pub fn other_symbol() -> u32 { 2 }\n",
        )
        .unwrap();
        let (root, ctx) = data_layer_context(project.path(), storage.path());
        ctx.update_config(|config| config.semantic.max_files = 1);
        let _fill =
            aft_engine::test_bridge::display_data::meaning::fill_with_constant_vectors_for_test(
                &root, 2,
            );
        wait_for_data_semantic(&ctx, |data| {
            data.serving().is_some_and(|meaning| {
                meaning.coverage().pending.is_empty() && meaning.coverage().past_cap == 1
            })
        });

        // The fill used constant two-dimensional vectors; the query gets
        // one too, as no embedding model runs in this test.
        let query = "where is the needle symbol implemented";
        let response = with_precomputed_query_vector(query, vec![1.0, 0.0], || {
            response_value(handle_semantic_search(&semantic_request(query, 5), &ctx))
        });
        assert_eq!(response["semantic_status"], "ready", "{response}");
        assert_eq!(response["complete"], false, "{response}");
        assert_eq!(response["semantic_gap"]["past_cap"], 1, "{response}");
        let text = response["text"].as_str().expect("text");
        assert!(
            text.contains(
                "Meaning search did not cover 1 files. Use exact search to check those files."
            ),
            "{text}"
        );
    }

    /// A fill whose embedding model cannot load leaves the meaning plane
    /// failed, and the reply says why, as today's failed index does.
    #[test]
    fn failed_semantic_lane_is_disclosed_in_the_reply_text() {
        let project = tempfile::tempdir().expect("create project dir");
        let storage = tempfile::tempdir().expect("create storage dir");
        let (root, ctx) = data_layer_context(project.path(), storage.path());
        let _failing = aft_engine::test_bridge::display_data::data_layer::meaning::fail_model_loads_for_test(
            &root,
            "ONNX Runtime not found. dlopen('libonnxruntime.dylib') failed: no such file. Run `npx @cortexkit/aft doctor --fix` to install it.",
        );
        wait_for_data_semantic(&ctx, |data| {
            matches!(data.status(), SemanticIndexStatus::Failed(_))
        });

        let response = response_value(handle_semantic_search(
            &semantic_request("where is the needle symbol implemented", 5),
            &ctx,
        ));
        let text = response["text"].as_str().expect("text");
        assert!(
            text.starts_with("Semantic search unavailable: ONNX Runtime not found."),
            "{text}"
        );
        assert!(text.contains("lexical fallback results follow."), "{text}");
        assert!(response["note"]
            .as_str()
            .expect("note")
            .starts_with("Semantic search unavailable: ONNX Runtime not found."));
        assert_eq!(response["semantic_status"], "unavailable");
    }

    /// A fill that finds ONNX Runtime missing while the plugin is still
    /// downloading it waits for the download, and the reply says so rather
    /// than calling the runtime missing.
    #[test]
    fn waiting_for_the_onnx_runtime_download_is_disclosed_as_waiting() {
        const CHILD: &str = "AFT_TEST_ONNX_DOWNLOAD_DISCLOSURE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            // An explicit runtime path bypasses the download check. A storage
            // override points it at a different directory, even if another test
            // clears the override after the checkout binds. Run this fixture alone
            // with neither override instead of changing the parent process's env.
            let name = concat!(
                module_path!(),
                "::waiting_for_the_onnx_runtime_download_is_disclosed_as_waiting"
            );
            let output =
                std::process::Command::new(std::env::current_exe().expect("test binary path"))
                    .args(["--exact", name.split_once("::").unwrap().1, "--nocapture"])
                    .env(CHILD, "1")
                    .env_remove("ORT_DYLIB_PATH")
                    .env_remove("AFT_STORAGE_DIR")
                    .output()
                    .expect("run ONNX download fixture in a separate process");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "ONNX download fixture exited with {}\n{stdout}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let project = tempfile::tempdir().expect("create project dir");
        let storage = tempfile::tempdir().expect("create storage dir");
        let (root, ctx) = data_layer_context(project.path(), storage.path());
        // The plugin holds this lock with its own PID until the download ends.
        let lock = storage
            .path()
            .join("onnxruntime")
            .join(".aft-onnx-installing");
        std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
        std::fs::write(&lock, format!("{}\n", std::process::id())).unwrap();
        let _failing =
            aft_engine::test_bridge::display_data::data_layer::meaning::fail_model_loads_for_test(
                &root,
                "ONNX Runtime not found. Simulated model load failure.",
            );
        wait_for_data_semantic(&ctx, |data| {
            let status = data.status();
            assert!(
                !matches!(status, SemanticIndexStatus::Failed(_)),
                "the meaning plane failed instead of waiting: {status:?}"
            );
            matches!(status, SemanticIndexStatus::Building { stage, .. }
                if stage == crate::semantic_index::WAITING_FOR_ONNX_RUNTIME_DOWNLOAD_STAGE)
        });

        let response = response_value(handle_semantic_search(
            &semantic_request("where is the needle symbol implemented", 5),
            &ctx,
        ));
        let text = response["text"].as_str().expect("text");
        assert!(
            text.starts_with(
                "Semantic search is waiting for the ONNX Runtime download to finish; lexical fallback results follow."
            ),
            "{text}"
        );
        assert!(!text.contains("doctor --fix"), "{text}");
        assert!(!text.contains("rebuilding"), "{text}");
    }

    /// A remote backend nothing listens on, before the first build attempt has
    /// reached it: no outage is recorded yet, and the reply and the status
    /// must still name the URL and the failure instead of "rebuilding".
    #[test]
    fn unreachable_backend_not_yet_reached_by_the_build_is_disclosed() {
        let (_backend, addr) =
            aft_engine::test_bridge::search_misc::semantic::reserved_refused_backend_for_test();
        let port = addr.port();
        let base_url = format!("http://127.0.0.1:{port}/v1");

        let project = tempfile::tempdir().expect("create project dir");
        let ctx =
            lexical_ready_context_with_semantic(project.path(), building("loading_artifacts"));
        ctx.update_config(|config| {
            config.semantic.backend = crate::config::SemanticBackend::OpenAiCompatible;
            config.semantic.base_url = Some(base_url.clone());
        });

        let response = poll_for_backend_verdict(
            || {
                response_value(handle_semantic_search(
                    &semantic_request("where is the needle symbol implemented", 5),
                    &ctx,
                ))
            },
            |response| response["semantic_status"] == "backend_unavailable",
        );
        let status = ctx.build_status_snapshot();
        aft_engine::test_bridge::search_misc::semantic::clear_embedding_backend_retry_status(
            project.path(),
        );

        let text = response["text"].as_str().expect("text");
        assert!(
            text.starts_with(&format!(
                "Semantic backend unavailable ({base_url}): embedding backend unreachable"
            )),
            "{text}"
        );
        assert!(text.contains("tcp connect to 127.0.0.1"), "{text}");
        assert!(!text.contains("rebuilding"), "{text}");
        assert_eq!(response["semantic_status"], "backend_unavailable");
        let semantic = &status["semantic_index"];
        assert_eq!(semantic["status"], "backend_unavailable", "{semantic}");
        assert_eq!(semantic["backend_url"], base_url.as_str());
        assert!(semantic["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("tcp connect to 127.0.0.1")));
    }

    /// The backend probe answers on its own thread, so a test repeats the
    /// request until the verdict arrives and returns the first reply that
    /// carries it, or the last reply once the deadline passes so the caller's
    /// assertion shows what it got. A refused local connect takes milliseconds
    /// on Linux and macOS but can take seconds on a loaded Windows runner, so
    /// the deadline is generous.
    fn poll_for_backend_verdict(
        mut request: impl FnMut() -> serde_json::Value,
        arrived: impl Fn(&serde_json::Value) -> bool,
    ) -> serde_json::Value {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let reply = request();
            if arrived(&reply) || std::time::Instant::now() >= deadline {
                return reply;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    static BLOCKING_BACKEND_PROBE: OnceLock<
        Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
    > = OnceLock::new();

    fn block_backend_probe_for_test(_: &str) -> Result<(), String> {
        let (started, release) = BLOCKING_BACKEND_PROBE
            .get()
            .and_then(|gate| {
                gate.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
            })
            .expect("install blocking backend probe channels");
        started
            .send(())
            .expect("signal blocked backend probe start");
        // Bounded so a regression that makes status or search wait on this
        // probe fails the test's elapsed-time check instead of hanging it.
        let _ = release.recv_timeout(Duration::from_secs(5));
        Ok(())
    }

    /// A backend probe that is still waiting must not make `status` or `search`
    /// wait; both should report the cached in-progress probe state.
    #[test]
    fn blackholed_backend_never_blocks_status_or_search() {
        let base_url = "http://127.0.0.1:1/v1".to_string();
        let project = tempfile::tempdir().expect("create project dir");
        let ctx =
            lexical_ready_context_with_semantic(project.path(), building("loading_artifacts"));
        ctx.update_config(|config| {
            config.semantic.backend = crate::config::SemanticBackend::OpenAiCompatible;
            config.semantic.base_url = Some(base_url.clone());
        });
        let (probe_started, probe_started_rx) = std::sync::mpsc::channel();
        let (release_probe, release_probe_rx) = std::sync::mpsc::channel();
        *BLOCKING_BACKEND_PROBE
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((probe_started, release_probe_rx));
        let probe_root = ctx.canonical_cache_root_opt().expect("semantic probe root");
        aft_engine::test_bridge::search_misc::semantic::start_remote_backend_probe_for_test(
            &probe_root,
            &base_url,
            block_backend_probe_for_test,
        );
        probe_started_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("wait for the backend probe to block");

        let request: RawRequest =
            serde_json::from_value(serde_json::json!({ "id": "status", "command": "status" }))
                .expect("status request");
        // The probe stays blocked until released below, so a status or search
        // that waited on it would never return. The bound only has to be far
        // below that; 5 s leaves room for a loaded Windows runner (1.4 s seen).
        let bound = Duration::from_secs(5);

        let started = std::time::Instant::now();
        let status = response_value(crate::commands::status::handle_status(&request, &ctx));
        let status_elapsed = started.elapsed();
        let started = std::time::Instant::now();
        let search = response_value(handle_semantic_search(
            &semantic_request("where is the needle symbol implemented", 5),
            &ctx,
        ));
        let search_elapsed = started.elapsed();

        assert!(status_elapsed < bound, "status took {status_elapsed:?}");
        assert!(search_elapsed < bound, "search took {search_elapsed:?}");
        let semantic = &status["semantic_index"];
        assert_eq!(
            semantic["stage"], "checking_embedding_backend",
            "{semantic}"
        );
        let text = search["text"].as_str().expect("text");
        assert!(
            text.starts_with(&format!(
                "Checking the semantic backend ({base_url}); lexical fallback results follow."
            )),
            "{text}"
        );

        release_probe
            .send(())
            .expect("release the blocked backend probe");
        let _ = poll_for_backend_verdict(
            || response_value(crate::commands::status::handle_status(&request, &ctx)),
            |status| status["semantic_index"]["stage"] != "checking_embedding_backend",
        );
        aft_engine::test_bridge::search_misc::semantic::clear_embedding_backend_retry_status(
            project.path(),
        );
    }

    /// The sidebar polls `status` without searching; that path must find the
    /// unreachable backend on its own.
    #[test]
    fn status_names_an_unreachable_backend_before_the_build_reaches_it() {
        let (_backend, addr) =
            aft_engine::test_bridge::search_misc::semantic::reserved_refused_backend_for_test();
        let port = addr.port();
        let base_url = format!("http://127.0.0.1:{port}/v1");

        let project = tempfile::tempdir().expect("create project dir");
        let ctx =
            lexical_ready_context_with_semantic(project.path(), building("loading_artifacts"));
        ctx.update_config(|config| {
            config.semantic.backend = crate::config::SemanticBackend::OpenAiCompatible;
            config.semantic.base_url = Some(base_url.clone());
        });
        let request: RawRequest =
            serde_json::from_value(serde_json::json!({ "id": "status", "command": "status" }))
                .expect("status request");

        let status = poll_for_backend_verdict(
            || response_value(crate::commands::status::handle_status(&request, &ctx)),
            |status| status["semantic_index"]["status"] == "backend_unavailable",
        );
        aft_engine::test_bridge::search_misc::semantic::clear_embedding_backend_retry_status(
            project.path(),
        );

        let semantic = &status["semantic_index"];
        assert_eq!(semantic["status"], "backend_unavailable", "{semantic}");
        assert_eq!(semantic["backend_url"], base_url.as_str());
        assert!(semantic["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("tcp connect to 127.0.0.1")));
    }

    /// A first fill against an embedding backend nothing listens on is retried
    /// later with nothing filled, so the meaning plane (the data layer's
    /// semantic index) reports itself waiting
    /// for the backend. The search reply used to call that "rebuilding"; it
    /// must name the backend outage instead, with the configured URL and the
    /// engine's reason, and status must report the backend unavailable.
    #[test]
    fn unreachable_backend_during_cold_build_is_disclosed_not_called_rebuilding() {
        let (_backend, addr) =
            aft_engine::test_bridge::search_misc::semantic::reserved_refused_backend_for_test();
        let base_url = format!("http://127.0.0.1:{}/v1", addr.port());
        let project = tempfile::tempdir().expect("create project dir");
        let storage = tempfile::tempdir().expect("create storage dir");
        let (root, ctx) = data_layer_context(project.path(), storage.path());
        ctx.update_config(|config| {
            config.semantic.backend = crate::config::SemanticBackend::OpenAiCompatible;
            config.semantic.model = "test-unreachable".to_string();
            config.semantic.base_url = Some(base_url.clone());
        });
        wait_for_data_semantic(&ctx, |data| {
            matches!(data.status(), SemanticIndexStatus::Building { stage, .. }
                if stage.starts_with("waiting_for_embedding_backend"))
        });

        let response = response_value(handle_semantic_search(
            &semantic_request("needle_symbol", 5),
            &ctx,
        ));
        let status = ctx.build_status_snapshot();
        aft_engine::test_bridge::search_misc::semantic::clear_embedding_backend_retry_status(&root);

        assert_eq!(response["success"], true, "{response}");
        assert_eq!(
            response["semantic_status"], "backend_unavailable",
            "{response}"
        );
        let text = response["text"].as_str().expect("text");
        assert!(
            text.starts_with(&format!("Semantic backend unavailable ({base_url}): ")),
            "unexpected disclosure: {text}"
        );
        assert!(text.contains("lexical fallback results follow."), "{text}");
        assert!(!text.contains("rebuilding"), "{text}");
        assert!(response["note"]
            .as_str()
            .expect("note")
            .starts_with(&format!("Semantic backend unavailable ({base_url})")));

        let semantic = &status["semantic_index"];
        assert_eq!(semantic["status"], "backend_unavailable", "{semantic}");
        assert_eq!(semantic["backend_url"], base_url.as_str(), "{semantic}");
        assert!(
            semantic["reason"]
                .as_str()
                .is_some_and(|reason| !reason.is_empty()),
            "{semantic}"
        );
    }

    #[test]
    fn empty_lexical_fallback_names_missing_semantic_coverage() {
        let text = format_lexical_unavailable_text(
            "Semantic index is loading.",
            &[],
            Path::new("/fixture"),
            "loading",
            None,
        );

        assert!(text.contains("0 lexical matches"));
        assert!(text.contains("semantic lane is unavailable"));
        assert!(text.contains("prose-style queries may match only via semantic"));
        assert!(!text.contains("lexical-only fallback returned 0"));
    }

    #[test]
    fn empty_degraded_grep_fallback_names_missing_semantic_coverage() {
        let result = GrepResult {
            index_sources_unavailable: false,
            index_read_gaps: Vec::new(),
            matches: Vec::new(),
            total_matches: 0,
            files_searched: 0,
            files_with_matches: 0,
            index_status: IndexStatus::Fallback,
            truncated: false,
            fully_degraded: true,
            engine_capped: false,
            walk_truncated: false,
            skipped_foreign_mounts: 0,
            missing_on_disk: 0,
            scan_deadline_reached: false,
            files_read_directly: 0,
            walk_bound: None,
            file_kinds: Default::default(),
        };
        let text = format_grep_lexical_unavailable_text(
            "Semantic index is loading.",
            &result,
            Path::new("/fixture"),
            "loading",
        );

        assert!(text.contains("0 lexical matches"));
        assert!(text.contains("semantic lane is unavailable"));
        assert!(!text.contains("lexical-only fallback returned 0"));
    }

    #[test]
    fn degraded_regex_grep_patterns_are_line_oriented() {
        let file = Path::new("/fixture/stderr.log");
        let content = "\n  566 pass\nx\n";
        let compiled = match pattern_compile::compile(
            r"^\s+[0-9]+ pass",
            pattern_compile::CompileOpts::default(),
        ) {
            pattern_compile::CompileResult::Ok(compiled) => compiled,
            other => panic!("compile regex: {other:?}"),
        };
        let mut total_matches = 0;
        let mut truncated = false;
        let mut matches = Vec::new();

        assert!(search_degraded_grep_file(
            file,
            content,
            &compiled,
            10,
            &mut total_matches,
            &mut truncated,
            &mut matches,
        ));
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].line, 2);
        assert_eq!(matches[0].line_text, "  566 pass");
        assert_eq!(matches[0].match_text, "  566 pass");
    }

    #[test]
    fn reply_catalog_search_lane_refusal() {
        let project = tempfile::tempdir().unwrap();
        let ctx = test_context(project.path());
        let lanes = SearchLaneStatus {
            trigram: IndexObservation::building(),
            semantic: IndexObservation::unavailable("semantic_backend_unavailable"),
            semantic_reload_started: false,
        };
        aft_base::host_tool_names::for_each_reply_catalog(|catalog, bare| {
            let search = if bare { "search" } else { "aft_search" };
            let response = lanes.refusal(&semantic_request("", 1), &ctx).unwrap();
            let message = response.data["message"].as_str().unwrap();
            assert_eq!(
                message.lines().next(),
                Some(format!("{search} has no ready index lane.").as_str()),
                "{catalog}: {message}"
            );
        });
    }

    #[test]
    fn refusal_message_names_both_lane_states() {
        let project = tempfile::tempdir().unwrap();
        let ctx = test_context(project.path());
        let lanes = SearchLaneStatus {
            trigram: IndexObservation::building(),
            semantic: IndexObservation::unavailable("semantic_backend_unavailable"),
            semantic_reload_started: false,
        };
        let response = lanes.refusal(&semantic_request("", 1), &ctx).unwrap();
        let rendered = crate::subc_format::format_response("search", &response, false);
        assert!(
            rendered.lines().any(|line| line == "trigram: building"),
            "{rendered}"
        );
        assert!(
            rendered
                .lines()
                .any(|line| line == "semantic: unavailable: semantic_backend_unavailable"),
            "{rendered}"
        );
        assert!(!rendered.contains("see lanes"));
        *ctx.semantic_index_status().write().unwrap() = SemanticIndexStatus::Building {
            stage: "embedding".into(),
            files: None,
            entries_done: Some(3),
            entries_total: Some(10),
        };
        let lanes = SearchLaneStatus {
            trigram: IndexObservation::off(),
            semantic: IndexObservation::building(),
            semantic_reload_started: false,
        };
        let response = lanes.refusal(&semantic_request("", 1), &ctx).unwrap();
        let rendered = crate::subc_format::format_response("search", &response, false);
        assert!(
            rendered.contains("trigram: unavailable: disabled"),
            "{rendered}"
        );
        assert!(rendered.contains("semantic: building 30%"), "{rendered}");
        *ctx.semantic_index_status().write().unwrap() = SemanticIndexStatus::Building {
            stage: "loading_artifacts".into(),
            files: None,
            entries_done: None,
            entries_total: None,
        };
        let response = lanes.refusal(&semantic_request("", 1), &ctx).unwrap();
        let rendered = crate::subc_format::format_response("search", &response, false);
        assert!(rendered.contains("semantic: loading"), "{rendered}");
    }

    #[test]
    fn ckdesk_search_runtime_not_observed_keeps_reason_but_explains_it_in_text() {
        let project = tempfile::tempdir().unwrap();
        let ctx = test_context(project.path());
        let lanes = SearchLaneStatus {
            trigram: IndexObservation::building(),
            semantic: IndexObservation::unavailable("runtime_not_observed"),
            semantic_reload_started: false,
        };
        let response = lanes.refusal(&semantic_request("", 1), &ctx).unwrap();
        assert_eq!(
            response.data["lanes"]["semantic"]["reason"],
            "runtime_not_observed"
        );
        let rendered = crate::subc_format::format_response("search", &response, false);
        let footer = rendered.lines().find(|line| line.starts_with("semantic: "));
        assert_eq!(footer, Some("semantic: no index ready or building for this project; open it in a main session or use grep"));
    }

    #[test]
    fn refusal_message_names_onnx_runtime_download_wait() {
        let project = tempfile::tempdir().unwrap();
        let ctx = test_context(project.path());
        let lanes = SearchLaneStatus {
            trigram: IndexObservation::building(),
            semantic: IndexObservation::building(),
            semantic_reload_started: false,
        };
        for (entries_done, entries_total) in [(None, None), (Some(3), Some(10))] {
            *ctx.semantic_index_status().write().unwrap() = SemanticIndexStatus::Building {
                stage: "waiting_for_onnx_runtime_download".into(),
                files: None,
                entries_done,
                entries_total,
            };
            let response = lanes.refusal(&semantic_request("", 1), &ctx).unwrap();
            let rendered = crate::subc_format::format_response("search", &response, false);
            assert!(
                rendered
                    .lines()
                    .any(|line| line == "semantic: waiting for ONNX Runtime download"),
                "{rendered}"
            );
        }
    }

    #[test]
    fn both_lanes_configured_off_refuse_with_no_search_lanes_enabled() {
        let project = tempfile::tempdir().expect("create project dir");
        let ctx = test_context(project.path());
        ctx.update_config(|config| {
            config.indexes.trigram = false;
            config.indexes.semantic = false;
        });
        let response = response_value(handle_semantic_search(
            &semantic_request("anything", 5),
            &ctx,
        ));
        assert_eq!(response["success"], false);
        assert_eq!(response["code"], "no_search_lanes_enabled");
        assert_eq!(response["lanes"]["trigram"]["status"], "off");
        assert_eq!(response["lanes"]["semantic"]["status"], "off");
    }

    /// Every word this module puts in a search reply is one the shared
    /// vocabulary lists, so a reader checked against that list can render all of
    /// them.
    #[test]
    fn search_reply_status_words_are_all_in_the_shared_vocabulary() {
        let statuses = [
            SemanticIndexStatus::ready(),
            SemanticIndexStatus::Building {
                stage: "loading_artifacts".to_string(),
                files: None,
                entries_done: None,
                entries_total: None,
            },
            SemanticIndexStatus::Disabled,
            SemanticIndexStatus::Failed("ONNX Runtime not found.".to_string()),
        ];

        for status in statuses {
            let label = semantic_status_label(&status);
            assert!(
                crate::semantic_index::SEMANTIC_INDEX_STATUS_WORDS.contains(&label),
                "{label} is sent to readers but is not in the shared vocabulary"
            );
        }
        // A ready index in a mass refresh replies `refreshing` from the
        // semantic search path rather than from `semantic_status_label`.
        assert!(crate::semantic_index::SEMANTIC_INDEX_STATUS_WORDS.contains(&"refreshing"));
        // A failed index must not borrow a progress word to describe itself.
        assert_eq!(
            semantic_status_label(&SemanticIndexStatus::Failed("boom".to_string())),
            "unavailable"
        );
    }

    /// No retry can install an ONNX Runtime that is not on the machine, so a
    /// fill that finds it missing (with no download running) leaves the
    /// semantic lane labelled with the missing runtime, not a retryable
    /// state.
    #[test]
    fn missing_runtime_labels_the_semantic_lane_with_the_runtime() {
        let project = tempfile::tempdir().expect("create project dir");
        let storage = tempfile::tempdir().expect("create storage dir");
        let (root, ctx) = data_layer_context(project.path(), storage.path());
        // The message the embedding init actually produces, so the test cannot
        // drift from the wording the daemon puts in the status.
        let missing_runtime = crate::semantic_index::format_embedding_init_error(
            "Failed to load ONNX Runtime shared library libonnxruntime.dylib via dlopen: no such file",
        );
        let _failing =
            aft_engine::test_bridge::display_data::data_layer::meaning::fail_model_loads_for_test(
                &root,
                &missing_runtime,
            );
        wait_for_data_semantic(&ctx, |data| {
            matches!(data.status(), SemanticIndexStatus::Failed(_))
        });

        let response = response_value(handle_semantic_search(
            &semantic_request_with_hint("retry snapshot", 5, "semantic"),
            &ctx,
        ));

        // The trigram lane answers; the semantic lane is labelled with the
        // missing-runtime cause rather than a retryable state.
        assert_eq!(response["success"], true);
        assert_eq!(response["lanes"]["semantic"]["status"], "unavailable");
        let expected_cause = if crate::feature_status::local_semantic_platform_supported() {
            "onnx_runtime_unavailable"
        } else {
            "semantic_platform_unsupported"
        };
        assert_eq!(response["lanes"]["semantic"]["reason"], expected_cause);
        // No reload of today's index was started for it.
        assert!(ctx.semantic_index_rx().lock().is_none());
    }

    #[test]
    fn regex_query_runs_without_semantic_index() {
        let project = tempfile::tempdir().expect("create project dir");
        let source_file = project.path().join("src/lib.rs");
        std::fs::create_dir_all(source_file.parent().expect("source parent"))
            .expect("create source dir");
        std::fs::write(&source_file, "pub fn exported() {}\n").expect("write source file");
        let ctx = test_context(project.path());
        *ctx.semantic_index_status()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = SemanticIndexStatus::Disabled;

        // aft_search refuses when no index lane is ready; this test
        // exercises query routing over a ready trigram lane.
        install_ready_search_index(&ctx, project.path());
        let response = response_value(handle_semantic_search(
            &semantic_request_with_hint(".*exported", 5, "regex"),
            &ctx,
        ));

        assert_eq!(response["success"], true);
        assert_eq!(response["interpreted_as"], "regex");
        assert_eq!(response["query_kind"], "Regex");
        assert_eq!(response["semantic_status"], "disabled");
        assert_eq!(response["results"][0]["kind"], "GrepLine");
    }

    /// Write `path` under `root` with a fixed modification time, so a test can
    /// place a file older or newer than the others without sleeping.
    fn write_with_age(root: &Path, path: &str, content: &str, age_secs: u64) {
        let full = root.join(path);
        std::fs::create_dir_all(full.parent().expect("fixture parent")).expect("create dir");
        std::fs::write(&full, content).expect("write fixture");
        let modified = std::time::SystemTime::now() - Duration::from_secs(age_secs);
        std::fs::File::options()
            .write(true)
            .open(&full)
            .and_then(|file| file.set_modified(modified))
            .expect("set fixture mtime");
    }

    /// An identifier alternation mentioned across many documentation files
    /// and defined in one source file must return the defining file first,
    /// however many other files match and however much newer they are. The
    /// regex route used to keep only the first matches its scan met (twice
    /// the page size) and sort them by modification time, so the definition
    /// was at best last on the page and usually not on it at all.
    #[test]
    fn regex_route_ranks_the_defining_file_before_many_mentions() {
        let project = tempfile::tempdir().expect("create project dir");
        let root = project.path();
        // The definition is the oldest file; everything else is newer.
        write_with_age(
            root,
            "src/hooks/useCart.js",
            "export function useCart() {\n  const addToCart = (item) => item;\n  const updateCartWithValidatedPrices = (cart) => cart;\n  return { addToCart, updateCartWithValidatedPrices };\n}\n",
            86_400,
        );
        for index in 0..4 {
            write_with_age(
                root,
                &format!("src/components/Product{index}.jsx"),
                "import { useCart } from '../hooks/useCart';\nexport const Product = () => {\n  const { addToCart } = useCart();\n  return <button onClick={() => addToCart(1)} />;\n};\n",
                3_600,
            );
        }
        for index in 0..32 {
            write_with_age(
                root,
                &format!("DOCS/cart-{index:02}.md"),
                "# Cart\n\nCall `addToCart` to add an item.\n\nThen `updateCartWithValidatedPrices` checks prices.\n",
                60,
            );
        }
        let ctx = test_context(root);
        *ctx.semantic_index_status()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = SemanticIndexStatus::Disabled;
        install_ready_search_index(&ctx, root);

        let response = response_value(handle_semantic_search(
            &semantic_request("addToCart|updateCartWithValidatedPrices", 10),
            &ctx,
        ));

        assert_eq!(response["success"], true);
        assert_eq!(response["interpreted_as"], "regex");
        let files: Vec<String> = response["results"]
            .as_array()
            .expect("results")
            .iter()
            .map(|result| {
                result["file"]
                    .as_str()
                    .expect("result file")
                    .replace('\\', "/")
            })
            .collect();
        assert!(
            files
                .first()
                .is_some_and(|file| file.ends_with("src/hooks/useCart.js")),
            "the defining file must come first: {files:?}"
        );
        // Each file is one result that carries its matching lines: the hook
        // leads with its declaration, then its other lines in file order.
        let hook = &response["results"][0];
        let hook_lines: Vec<u64> = hook["lines"]
            .as_array()
            .expect("hook lines")
            .iter()
            .map(|line| line["line"].as_u64().expect("line number"))
            .collect();
        assert_eq!(hook_lines, [2, 3, 4]);
        assert_eq!(hook["more_in_file"], 0);
        // Source that uses the identifier comes before documentation.
        let first_doc = files.iter().position(|file| file.contains("/DOCS/"));
        let last_component = files.iter().rposition(|file| file.contains("/components/"));
        assert!(
            last_component.is_some_and(|component| first_doc.is_none_or(|doc| component < doc)),
            "components must precede docs: {files:?}"
        );
        // Every file was examined and every matching line counted: 3 lines in
        // the hook, 2 in each component, 2 in each document.
        let text = response["text"].as_str().expect("text");
        assert!(
            text.contains("37 files match (75 matching lines);") && !text.contains("(capped)"),
            "footer must count every match exactly: {text}"
        );
    }

    fn result_files(response: &serde_json::Value) -> Vec<String> {
        response["results"]
            .as_array()
            .expect("results")
            .iter()
            .map(|result| {
                let file = result["file"]
                    .as_str()
                    .expect("result file")
                    .replace('\\', "/");
                file.rsplit('/').next().unwrap_or_default().to_string()
            })
            .collect()
    }

    /// A regex pass stopped by its file bound must say so even when every
    /// result it found fits on the page. Without the disclosure a short,
    /// complete-looking list would read as every match in the project.
    #[test]
    fn bounded_regex_route_discloses_even_when_all_results_fit() {
        let project = tempfile::tempdir().expect("create project dir");
        for (name, content) in [("a.txt", "a to b\n"), ("b.txt", "ab\n"), ("c.txt", "a b\n")] {
            std::fs::write(project.path().join(name), content).expect("write fixture");
        }
        let ctx = test_context(project.path());
        *ctx.semantic_index_status()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = SemanticIndexStatus::Disabled;
        install_ready_search_index(&ctx, project.path());

        regex_route::MAX_EXAMINED_FILES_OVERRIDE.with(|limit| limit.set(Some(1)));
        let response = response_value(handle_semantic_search(&semantic_request("a.*b", 10), &ctx));
        regex_route::MAX_EXAMINED_FILES_OVERRIDE.with(|limit| limit.set(None));

        assert_eq!(response["success"], true);
        assert_eq!(response["interpreted_as"], "regex");
        // `a.*b` has no trigram, so all three files are candidates; the file
        // bound set to 1 above lets only the first (a.txt, by path) be read.
        assert_eq!(result_files(&response), ["a.txt"]);
        let text = response["text"].as_str().expect("text");
        assert!(text.contains("examined 1 of 3 candidate files"), "{text}");
        // The trailer is rendered from this envelope; without it a short list
        // would read as complete.
        let envelope = &response["results_list_envelope"];
        assert_eq!(
            envelope["reason"], "budget",
            "a bounded pass needs a trailer: {response}"
        );
        assert_eq!(envelope["shown"], 1);
        assert_eq!(envelope["total"]["kind"], "at_least");
        assert!(text.contains("(capped)"), "{text}");
    }

    /// The same string read as a literal (the route's fallback when a query
    /// does not compile, or its tokens are too short to rank) and as a regex
    /// are different searches. The route keeps no cache, and each reading
    /// must get its own results however the calls interleave.
    #[test]
    fn regex_route_keeps_literal_and_regex_readings_apart() {
        let project = tempfile::tempdir().expect("create project dir");
        std::fs::write(project.path().join("pipe.rs"), "let s = \"alpha|omega\";\n")
            .expect("write pipe.rs");
        std::fs::write(project.path().join("alpha.rs"), "fn alpha() {}\n").expect("write alpha.rs");
        let ctx = test_context(project.path());
        install_ready_search_index(&ctx, project.path());
        let compile = |literal: bool| match pattern_compile::compile(
            "alpha|omega",
            CompileOpts {
                literal,
                ..CompileOpts::default()
            },
        ) {
            CompileResult::Ok(compiled) => compiled,
            _ => panic!("pattern compiles"),
        };
        let files = |literal: bool| {
            let (result, note) = ranked_regex_route_result(
                &ctx,
                project.path(),
                &compile(literal),
                false,
                "alpha|omega",
            )
            .expect("ready index")
            .unwrap();
            assert!(note.is_none());
            result
                .summary
                .matches
                .iter()
                .map(|m| m.file.file_name().unwrap().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };

        assert_eq!(files(true), ["pipe.rs"]);
        // The declaration outranks the string that mentions both names.
        assert_eq!(files(false), ["alpha.rs", "pipe.rs"]);
        assert_eq!(files(true), ["pipe.rs"]);
    }

    #[test]
    fn search_response_echoes_include_tests_and_returns_test_files() {
        let project = tempfile::tempdir().expect("create project dir");
        let test_file = project.path().join("tests/search_test.rs");
        std::fs::create_dir_all(test_file.parent().expect("test parent")).expect("create test dir");
        std::fs::write(&test_file, "fn included_only_in_test() {}\n").expect("write test file");
        let ctx = test_context(project.path());
        *ctx.semantic_index_status()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = SemanticIndexStatus::Disabled;
        let request: RawRequest = serde_json::from_value(serde_json::json!({
            "id": "include-tests-search",
            "command": "semantic_search",
            "query": ".*included_only_in_test",
            "top_k": 5,
            "include_tests": true,
        }))
        .expect("build include-tests request");

        // aft_search refuses when no index lane is ready; this test
        // exercises query routing over a ready trigram lane.
        install_ready_search_index(&ctx, project.path());
        let response = response_value(handle_semantic_search(&request, &ctx));

        assert_eq!(response["success"], true);
        assert_eq!(response["include_tests"], true);
        assert_eq!(response["results"][0]["kind"], "GrepLine");
        // The response spells the path with the host separator.
        assert!(response["results"][0]["file"]
            .as_str()
            .is_some_and(|path| path.replace('\\', "/").ends_with("tests/search_test.rs")));
    }

    #[test]
    fn auto_regexlike_uncompilable_query_falls_back_to_literal() {
        let project = tempfile::tempdir().expect("create project dir");
        let source_file = project.path().join("src/lib.rs");
        std::fs::create_dir_all(source_file.parent().expect("source parent"))
            .expect("create source dir");
        // The fallback recompiles as an escaped literal, so the exact needle
        // must be present for this test to produce a match.
        std::fs::write(
            &source_file,
            "// assert_ne!(.*route_channel\nassert_ne!(route_channel, 0);\n",
        )
        .expect("write source file");
        let ctx = test_context(project.path());

        // aft_search refuses when no index lane is ready; this test
        // exercises query routing over a ready trigram lane.
        install_ready_search_index(&ctx, project.path());
        let response = response_value(handle_semantic_search(
            &semantic_request_with_hint("assert_ne!(.*route_channel", 5, "auto"),
            &ctx,
        ));

        assert_eq!(response["success"], true);
        assert_eq!(response["interpreted_as"], "literal");
        let results = response["results"].as_array().expect("results array");
        assert!(
            !results.is_empty(),
            "expected literal fallback result, got {results:?}"
        );
        assert_eq!(response["results"][0]["source"], "literal");
        assert_eq!(
            response["results"][0]["match_text"],
            "assert_ne!(.*route_channel"
        );
        let warnings = response["warnings"].as_array().expect("warnings array");
        let fallback_warning = warnings
            .iter()
            .filter_map(|warning| warning.as_str())
            .find(|warning| warning.contains("searched literally instead"))
            .expect("fallback warning");
        assert!(fallback_warning.contains("unclosed group"));
        assert!(fallback_warning.contains("Use grep when explicit regex lane control is required."));
    }

    #[test]
    fn legacy_regex_hint_is_ignored_for_uncompilable_query() {
        let project = tempfile::tempdir().expect("create project dir");
        let ctx = test_context(project.path());

        // aft_search refuses when no index lane is ready; this test
        // exercises query routing over a ready trigram lane.
        install_ready_search_index(&ctx, project.path());
        let response = response_value(handle_semantic_search(
            &semantic_request_with_hint("assert_ne!(.*route_channel", 5, "regex"),
            &ctx,
        ));

        assert_eq!(response["success"], true);
        assert_eq!(response["interpreted_as"], "literal");
        assert!(response["text"]
            .as_str()
            .expect("literal fallback text")
            .contains("Found 0"));
    }

    #[test]
    fn valid_auto_regex_query_stays_regex_without_fallback_warning() {
        let project = tempfile::tempdir().expect("create project dir");
        let source_file = project.path().join("src/lib.rs");
        std::fs::create_dir_all(source_file.parent().expect("source parent"))
            .expect("create source dir");
        std::fs::write(&source_file, "let route_alpha_channel = 1;\n").expect("write source file");
        let ctx = test_context(project.path());

        // aft_search refuses when no index lane is ready; this test
        // exercises the walk route taken while only the semantic lane is ready.
        install_ready_semantic_lane(&ctx, project.path());
        let response = response_value(handle_semantic_search(
            &semantic_request_with_hint("route_.*channel", 5, "auto"),
            &ctx,
        ));

        assert_eq!(response["success"], true);
        assert_eq!(response["interpreted_as"], "regex");
        assert_eq!(response["results"][0]["source"], "regex");
        let warnings = response["warnings"].as_array().expect("warnings array");
        assert!(!warnings.iter().any(|warning| {
            warning
                .as_str()
                .expect("warning")
                .contains("searched literally instead")
        }));
    }

    #[test]
    fn auto_short_token_warns_and_runs_grep_line_results() {
        let project = tempfile::tempdir().expect("create project dir");
        let source_file = project.path().join("src/lib.rs");
        std::fs::create_dir_all(source_file.parent().expect("source parent"))
            .expect("create source dir");
        std::fs::write(&source_file, "id = 1\n").expect("write source file");
        let ctx = test_context(project.path());

        // aft_search refuses when no index lane is ready; this test
        // exercises the walk route taken while only the semantic lane is ready.
        install_ready_semantic_lane(&ctx, project.path());
        let response = response_value(handle_semantic_search(
            &semantic_request_with_hint("id", 5, "literal"),
            &ctx,
        ));

        assert_eq!(response["success"], true);
        assert_eq!(response["interpreted_as"], "literal");
        assert!(response["warnings"][0]
            .as_str()
            .expect("warning")
            .contains("shorter than 3"));
    }

    #[test]
    fn unsupported_regex_auto_falls_back_to_literal() {
        let project = tempfile::tempdir().expect("create project dir");
        let ctx = test_context(project.path());

        // aft_search refuses when no index lane is ready; this test
        // exercises query routing over a ready trigram lane.
        install_ready_search_index(&ctx, project.path());
        let response = response_value(handle_semantic_search(
            &semantic_request_with_hint("(?=foo)", 5, "regex"),
            &ctx,
        ));

        assert_eq!(response["success"], true);
        assert_eq!(response["interpreted_as"], "literal");
        assert!(response["warnings"]
            .as_array()
            .expect("warnings")
            .iter()
            .any(|warning| warning
                .as_str()
                .is_some_and(|text| text.contains("searched literally instead"))));
    }

    #[test]
    fn humanize_degraded_reason_messages() {
        let reasons = vec![
            "home_root".to_string(),
            "watcher_unavailable".to_string(),
            "custom".to_string(),
        ];
        let human = humanize_degraded_reasons(&reasons);
        assert!(human[0].contains("home directory"));
        assert_eq!(
            human[1],
            "file watcher unavailable; continuing without live external-change invalidation"
        );
        assert_eq!(human[2], "(Degraded: custom)");
        assert!(human.join("; ").contains("; "));
    }

    fn rerank_shape(kind: QueryKind) -> QueryShape {
        QueryShape {
            kind,
            weights: query_shape::ShapeWeights {
                semantic: 0.0,
                lexical: 0.0,
                should_use_lexical: false,
            },
        }
    }

    fn semantic_candidate(
        file: &str,
        name: &str,
        qualified_name: Option<&str>,
        kind: SymbolKind,
        score: f32,
    ) -> SemanticResult {
        SemanticResult {
            file: PathBuf::from(file),
            name: name.to_string(),
            qualified_name: qualified_name.map(str::to_string),
            kind,
            start_line: 0,
            end_line: 0,
            exported: false,
            snippet: String::new(),
            score,
            rank_score: score,
            cap_protected: false,
            source: "semantic",
        }
    }

    fn candidate_rank<'a>(results: &'a [SemanticResult], name: &str) -> &'a SemanticResult {
        results
            .iter()
            .find(|result| result.name == name)
            .expect("candidate present")
    }

    #[test]
    fn type_concept_identifier_detector_fires_only_for_titlecase_concepts() {
        for query in [
            "Engine implementations",
            "Engine handlers",
            "Allocation strategies",
            "EngineFactory implementations",
        ] {
            let shape = query_shape::classify(query);
            assert_eq!(shape.kind, QueryKind::Identifier, "{query}");
            assert!(
                query_shape::is_type_concept_identifier_query(query, &shape),
                "{query} should get definition priors"
            );
        }

        for query in [
            "engineFactory",
            "useState hook",
            "parseConfig option",
            "Engine",
        ] {
            let shape = query_shape::classify(query);
            assert_eq!(shape.kind, QueryKind::Identifier, "{query}");
            assert!(
                !query_shape::is_type_concept_identifier_query(query, &shape),
                "{query} should keep Identifier priors inert"
            );
        }

        for query in ["get user", "parse config"] {
            let shape = query_shape::classify(query);
            assert_eq!(shape.kind, QueryKind::NaturalLanguage, "{query}");
            assert!(!query_shape::is_type_concept_identifier_query(
                query, &shape
            ));
        }
    }

    #[test]
    fn type_concept_identifier_diversity_cap_limits_repeated_clusters_only() {
        let shape = rerank_shape(QueryKind::Identifier);
        let mut repeated_candidates = vec![
            semantic_candidate(
                "/project/src/a.ts",
                "Engine",
                Some("Engine"),
                SymbolKind::Class,
                0.90,
            ),
            semantic_candidate(
                "/project/src/b.ts",
                "Engine",
                Some("Engine"),
                SymbolKind::Class,
                0.89,
            ),
            semantic_candidate(
                "/project/src/c.ts",
                "Engine",
                Some("Engine"),
                SymbolKind::Class,
                0.88,
            ),
        ];
        rerank_semantic_candidates(&mut repeated_candidates, &shape, "Engine implementations");
        assert_eq!(repeated_candidates.len(), 2);
        assert!(repeated_candidates
            .iter()
            .all(|result| result.name == "Engine"));

        let mut distinct_candidates = vec![
            semantic_candidate(
                "/project/src/renderer.ts",
                "Renderer",
                Some("Renderer"),
                SymbolKind::Class,
                0.80,
            ),
            semantic_candidate(
                "/project/src/parser.ts",
                "Parser",
                Some("Parser"),
                SymbolKind::Class,
                0.79,
            ),
            semantic_candidate(
                "/project/src/planner.ts",
                "Planner",
                Some("Planner"),
                SymbolKind::Class,
                0.78,
            ),
        ];
        rerank_semantic_candidates(&mut distinct_candidates, &shape, "Engine implementations");
        assert_eq!(distinct_candidates.len(), 3);
        assert!(distinct_candidates
            .iter()
            .all(|result| result.rank_score > result.score));
    }

    #[test]
    fn type_concept_identifier_exact_name_boost_composes_with_kind_prior() {
        let shape = rerank_shape(QueryKind::Identifier);
        let mut candidates = vec![
            semantic_candidate(
                "/project/src/engine.ts",
                "Engine",
                Some("Engine"),
                SymbolKind::Class,
                0.70,
            ),
            semantic_candidate(
                "/project/src/renderer.ts",
                "Renderer",
                Some("Renderer"),
                SymbolKind::Class,
                0.75,
            ),
        ];

        rerank_semantic_candidates(&mut candidates, &shape, "Engine implementations");
        let named = candidate_rank(&candidates, "Engine");
        let sibling = candidate_rank(&candidates, "Renderer");

        assert!(named.rank_score > sibling.rank_score);
        assert!((named.rank_score - (0.70 * 1.08 * 1.20)).abs() < 0.0001);
        assert!((sibling.rank_score - (0.75 * 1.08)).abs() < 0.0001);
    }

    #[test]
    fn natural_language_diversity_cap_limits_repeated_name_kind_clusters() {
        let nl_shape = rerank_shape(QueryKind::NaturalLanguage);
        let mixed_shape = rerank_shape(QueryKind::Mixed);
        let candidates = vec![
            semantic_candidate(
                "/project/src/a.ts",
                "engineFactory",
                None,
                SymbolKind::Variable,
                0.90,
            ),
            semantic_candidate(
                "/project/src/b.ts",
                "engineFactory",
                None,
                SymbolKind::Variable,
                0.89,
            ),
            semantic_candidate(
                "/project/src/c.ts",
                "engineFactory",
                None,
                SymbolKind::Variable,
                0.88,
            ),
        ];

        let mut nl_candidates = candidates.clone();
        rerank_semantic_candidates(
            &mut nl_candidates,
            &nl_shape,
            "engine factory implementations",
        );
        assert_eq!(nl_candidates.len(), 2);

        let mut mixed_candidates = candidates;
        rerank_semantic_candidates(
            &mut mixed_candidates,
            &mixed_shape,
            "engineFactory implementations",
        );
        assert_eq!(mixed_candidates.len(), 3);
        assert!(mixed_candidates
            .iter()
            .all(|result| (result.rank_score - result.score).abs() < f32::EPSILON));
    }

    #[test]
    fn exact_name_boost_does_not_cap_protect_near_zero_common_names() {
        let shape = rerank_shape(QueryKind::Identifier);
        let mut candidates = vec![semantic_candidate(
            "/project/src/list.ts",
            "List",
            Some("List"),
            SymbolKind::Class,
            0.01,
        )];

        rerank_semantic_candidates(&mut candidates, &shape, "List");

        assert!((candidates[0].rank_score - 0.012).abs() < 0.0001);
        assert!(!candidates[0].cap_protected);
    }

    #[test]
    fn empty_semantic_index_skips_query_dimension_check() {
        let project = tempfile::tempdir().expect("create project dir");
        let (base_url, handle) = start_mock_embedding_server();
        let ctx = crate::test_context(
            Box::new(TreeSitterProvider::new()),
            Config {
                project_root: Some(project.path().to_path_buf()),
                semantic: SemanticBackendConfig {
                    backend: SemanticBackend::OpenAiCompatible,
                    model: "test-embedding".to_string(),
                    base_url: Some(base_url),
                    base_url_template: None,
                    api_key: None,
                    timeout_ms: 5_000,
                    query_timeout_ms: 3_000,
                    max_batch_size: 64,
                    max_files: 20_000,
                    ..Default::default()
                },
                ..Config::default()
            },
        );
        *ctx.semantic_index_status()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = SemanticIndexStatus::ready();
        *ctx.semantic_index()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(SemanticIndex::new(project.path().to_path_buf(), 384));

        let response = response_value(handle_semantic_search(
            &semantic_request("anything", 5),
            &ctx,
        ));

        assert_eq!(
            response["success"], true,
            "response should not fail: {response:?}"
        );
        assert_eq!(response["status"], "ready");
        assert_eq!(response["semantic_status"], "ready");
        assert!(response["results"].as_array().expect("results").is_empty());
        handle.join().expect("embedding server thread");
    }

    /// While a large batch of files has its vectors masked for re-embedding,
    /// a search reply must not present the semantic lane as complete: it says
    /// `refreshing`, marks the reply partial, and opens with a disclosure. Once
    /// the refresh drains, the same query is reported ready again.
    #[test]
    fn mass_refresh_discloses_a_partial_semantic_lane_until_it_finishes() {
        let project = tempfile::tempdir().expect("create project dir");
        let (base_url, handle) = start_mock_embedding_server();
        let ctx = crate::test_context(
            Box::new(TreeSitterProvider::new()),
            Config {
                project_root: Some(project.path().to_path_buf()),
                semantic: SemanticBackendConfig {
                    backend: SemanticBackend::OpenAiCompatible,
                    model: "test-embedding".to_string(),
                    base_url: Some(base_url),
                    base_url_template: None,
                    api_key: None,
                    timeout_ms: 5_000,
                    query_timeout_ms: 3_000,
                    max_batch_size: 64,
                    max_files: 20_000,
                    ..Default::default()
                },
                ..Config::default()
            },
        );
        let pending = crate::context::SEMANTIC_MASS_REFRESH_MIN_FILES + 5;
        let paths = (0..pending)
            .map(|ordinal| project.path().join(format!("file_{ordinal}.rs")))
            .collect::<Vec<_>>();
        let mut status = SemanticIndexStatus::ready();
        for path in &paths {
            status.add_refreshing_file(path.clone());
        }
        *ctx.semantic_index_status()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = status;
        *ctx.semantic_index()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(SemanticIndex::new(project.path().to_path_buf(), 384));

        let response = response_value(handle_semantic_search(
            &semantic_request("anything", 5),
            &ctx,
        ));
        handle.join().expect("embedding server thread");

        assert_eq!(response["success"], true, "{response:?}");
        assert_eq!(response["semantic_status"], "refreshing");
        assert_eq!(response["status"], "partial");
        assert_eq!(response["complete"], false);
        let disclosure = semantic_mass_refresh_disclosure(pending);
        assert!(
            response["text"]
                .as_str()
                .expect("text")
                .starts_with(&disclosure),
            "{response:?}"
        );
        assert_eq!(response["note"], disclosure);

        {
            let mut status = ctx
                .semantic_index_status()
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for path in &paths {
                status.complete_refreshing_file(path);
            }
        }
        // The query vector is cached from the first call, so no second
        // embedding request is needed.
        let response = response_value(handle_semantic_search(
            &semantic_request("anything", 5),
            &ctx,
        ));
        assert_eq!(response["success"], true, "{response:?}");
        assert_eq!(response["semantic_status"], "ready");
        assert_eq!(response["status"], "ready");
        assert_eq!(response["complete"], true);
        assert!(response.get("note").is_none(), "{response:?}");
    }

    #[test]
    fn matching_line_prefers_the_line_with_identifier_variants() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("transform-mode.ts");
        std::fs::write(
            &file,
            "// transform configuration\nexport function resolveTransformMode() {}\nconst unrelated = true;\n",
        )
        .expect("write matching-line fixture");

        let matched = matching_line_from_source(
            &file,
            "how is transform_mode resolved for every transform pass",
            None,
        )
        .expect("matching line");

        assert_eq!(matched.0, 1);
        assert_eq!(matched.1, "export function resolveTransformMode() {}");
    }

    #[test]
    fn lexical_exactness_reuses_exact_preparation_and_reads_edits() {
        use crate::search_hot_path_measurements::{counts, reset};
        let project = tempfile::tempdir().unwrap();
        let path = project.path().join("shared_normalization.rs");
        let bytes = b"// shared lexical normalization fixture\r\npub fn cache_sharing() {\r\n    let marker = \"CacheSharingMarker\";\r\n}\r\n// invalid utf8: \xff\n";
        fs::write(&path, bytes).unwrap();
        let query = "CacheSharingMarker";
        let tokens = exact_lane::exact_verification_tokens(query);
        reset();
        assert_eq!(
            lexical_candidate_exactness(&path, query, &tokens),
            (true, 1, Some(1))
        );
        assert_eq!(counts().exact_preparations, 1);
        let exact = exact_lane::verify_cached_exact_matches_in_text_with_member(
            &path,
            &String::from_utf8_lossy(bytes),
            blake3::hash(bytes),
            &normalize_exact_phrase(query),
            &tokens,
            None,
        );
        assert!(exact.is_some());
        assert_eq!(
            counts().exact_preparations,
            1,
            "exact verification must reuse lexical preparation"
        );

        let edited = String::from_utf8_lossy(bytes).replace(query, "DifferentMarker");
        fs::write(&path, &edited).unwrap();
        assert_eq!(
            lexical_candidate_exactness(&path, query, &tokens),
            (false, 0, None)
        );
        assert_eq!(
            counts().exact_preparations,
            2,
            "a content edit must prepare new bytes"
        );
        assert!(exact_lane::verify_cached_exact_matches_in_text_with_member(
            &path,
            &edited,
            blake3::hash(edited.as_bytes()),
            &normalize_exact_phrase(query),
            &tokens,
            None,
        )
        .is_none());
        assert_eq!(counts().exact_preparations, 2);
    }

    fn reference_best_content_line<'a>(
        source: &'a str,
        compact_tokens: &[String],
    ) -> Option<(usize, usize, &'a str)> {
        source
            .lines()
            .enumerate()
            .filter_map(|(line_index, line)| {
                let compact_line = line
                    .chars()
                    .filter(|character| character.is_alphanumeric())
                    .flat_map(char::to_lowercase)
                    .collect::<String>();
                let score = compact_tokens
                    .iter()
                    .map(|token| {
                        if compact_line.contains(token) {
                            token.len().saturating_mul(4)
                        } else {
                            token
                                .as_bytes()
                                .windows(3)
                                .filter(|trigram| {
                                    compact_line
                                        .as_bytes()
                                        .windows(3)
                                        .any(|candidate| candidate == *trigram)
                                })
                                .count()
                        }
                    })
                    .sum::<usize>();
                (score > 0).then_some((score, line_index, line))
            })
            .max_by(|left, right| left.0.cmp(&right.0).then_with(|| right.1.cmp(&left.1)))
    }

    #[test]
    fn matching_line_compact_buffer_preserves_line_boundaries_and_normalization() {
        let source = "  Alpha\tBETA \r\n\nİ café 中中中\u{2003}tail\nabc\ndef\n";
        let prepared = MatchingSource::new(source);
        for (line, stored) in source.lines().zip(&prepared.lines) {
            assert_eq!(
                &prepared.compact[stored.compact.clone()],
                line.chars()
                    .filter(|ch| ch.is_alphanumeric())
                    .flat_map(char::to_lowercase)
                    .collect::<String>()
            );
        }
        assert_eq!(prepared.compact.capacity(), prepared.compact.len());
        let boundary = MatchingSource::new("ab\nc");
        assert_eq!(boundary.best_line("ab\nc", &["abc".into()]), None);
        assert_eq!(
            boundary
                .lines
                .iter()
                .map(|line| line.compact.len())
                .sum::<usize>(),
            3
        );
    }

    #[test]
    fn matching_line_phrase_prepares_only_possible_lines() {
        let mut source = "unrelated line\n".repeat(5_000);
        source.push_str("TARGET wrong\r\n\n  target\tVALUE\r\ntarget value\n");
        MATCHING_PHRASE_LINES_PREPARED.with(|count| count.set(0));
        assert_eq!(
            matching_phrase_line(&source, "target value"),
            Some((5_002, "  target\tVALUE"))
        );
        assert_eq!(MATCHING_PHRASE_LINES_PREPARED.with(|count| count.get()), 2);
        MATCHING_PHRASE_LINES_PREPARED.with(|count| count.set(0));
        assert_eq!(matching_phrase_line(&source, "absent word"), None);
        assert_eq!(MATCHING_PHRASE_LINES_PREPARED.with(|count| count.get()), 0);
    }

    #[test]
    fn matching_line_phrase_prefilter_is_differentially_byte_identical() {
        let glyphs = [
            'a', 'A', 'b', 'c', 'é', 'É', 'İ', '中', '🙂', '_', ' ', '\t', '\r', '\n', '\u{2003}',
        ];
        let mut random = 0x7a31_5d09_4c2e_8b17_u64;
        let mut next = || {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            random
        };
        for case in 0..400 {
            let mut source = (0..(next() % 700))
                .map(|_| glyphs[next() as usize % glyphs.len()])
                .collect::<String>();
            source.push_str("\r\n xxALPHA\tBeTA_suffix\nİ café 中中中\u{2003}tail\r\nlast\r");
            for phrase in [
                "alpha beta",
                "é",
                "É",
                "İ café",
                "中中中 tail",
                "last",
                "a",
                " ",
                "",
                "missing",
                "beTA_suffix",
            ] {
                let phrase = exact_lane::normalize_exact_phrase(phrase);
                let expected = (!phrase.is_empty())
                    .then(|| {
                        source.lines().enumerate().find(|(_, line)| {
                            exact_lane::normalize_exact_phrase(line).contains(&phrase)
                        })
                    })
                    .flatten();
                assert_eq!(
                    matching_phrase_line(&source, &phrase),
                    expected,
                    "case {case}: {phrase:?}"
                );
            }
        }
        for source in [
            "",
            "\n",
            "word\r",
            "word\r\n",
            "xxword word\n",
            "\n\nword\n",
        ] {
            let expected = source
                .lines()
                .enumerate()
                .find(|(_, line)| exact_lane::normalize_exact_phrase(line).contains("word"));
            assert_eq!(matching_phrase_line(source, "word"), expected);
        }
    }

    #[test]
    fn matching_line_packed_storage_does_not_increase_cache_charge() {
        type LegacyLine = (String, String, std::sync::OnceLock<Box<[[u8; 3]]>>);
        for source in [
            "",
            " \t\r\n\n",
            "İ café 中中中\u{2003}tail\nabc\ndef\n",
            include_str!("mod.rs"),
        ] {
            let legacy = source
                .lines()
                .map(|line| {
                    (
                        exact_lane::normalize_exact_phrase(line),
                        line.chars()
                            .filter(|ch| ch.is_alphanumeric())
                            .flat_map(char::to_lowercase)
                            .collect::<String>(),
                        std::sync::OnceLock::new(),
                    )
                })
                .collect::<Vec<LegacyLine>>();
            let legacy_bytes = std::mem::size_of::<Vec<LegacyLine>>()
                + legacy.capacity() * std::mem::size_of::<LegacyLine>()
                + legacy
                    .iter()
                    .map(|(normalized, compact, _)| {
                        normalized.capacity()
                            + compact.capacity()
                            + compact.len().saturating_sub(2) * 3
                    })
                    .sum::<usize>();
            let packed_bytes = MatchingSource::new(source).retained_bytes();
            // Only the source-wide String header is new fixed overhead;
            // every nonempty line saves headers and per-string spare capacity.
            assert!(packed_bytes <= legacy_bytes + std::mem::size_of::<String>());
            eprintln!("matching storage: {} source bytes, {legacy_bytes} legacy charge, {packed_bytes} packed charge", source.len());
        }
    }

    #[test]
    fn matching_line_trigram_set_is_differentially_byte_identical() {
        let tie_tokens = vec!["abcxxx".to_string()];
        let tied = best_content_line("abc\nabc", &tie_tokens).expect("positive tied scores");
        assert_eq!(
            (tied.0, tied.1),
            (1, 0),
            "the first equal-scoring line wins"
        );
        let repeated_trigram_tokens = vec!["aaaaaaaaab".to_string()];
        let repeated_trigram_expected =
            reference_best_content_line("aaaaaaaaa", &repeated_trigram_tokens);
        assert_eq!(
            repeated_trigram_expected.map(|(score, _, _)| score),
            Some(7),
            "duplicate query trigrams each contribute to the score"
        );
        assert_eq!(
            best_content_line("aaaaaaaaa", &repeated_trigram_tokens).map(|(score, _, _)| score),
            repeated_trigram_expected.map(|(score, _, _)| score)
        );

        let glyphs = ['a', 'b', 'c', 'x', 'é', 'ß', '中', '🙂', '_', ' '];
        let mut random = 0x7a31_5d09_4c2e_8b17_u64;
        let mut next = || {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            random
        };

        for case in 0..240 {
            let line_count = (next() % 32) as usize;
            let mut lines = Vec::with_capacity(line_count + 3);
            for line_index in 0..line_count {
                if line_index % 11 == 0 {
                    lines.push(String::new());
                }
                let length = (next() % 160) as usize;
                let line = (0..length)
                    .map(|_| glyphs[(next() as usize) % glyphs.len()])
                    .collect::<String>();
                lines.push(line);
            }
            if case % 3 == 0 {
                lines.push("a".repeat(5_000));
            }
            if case % 5 == 0 {
                lines.push("abababababababab".to_string());
            }
            let source = lines.join("\n");

            let mut compact_tokens = vec![
                "aaaaaaaaaa".to_string(),
                "aaaaaaaaab".to_string(),
                "abababab".to_string(),
                "éééé".to_string(),
                "中中中".to_string(),
            ];
            let token_count = (next() % 9) as usize;
            for _ in 0..token_count {
                let length = 3 + (next() % 12) as usize;
                compact_tokens.push(
                    (0..length)
                        .map(|_| glyphs[(next() as usize) % glyphs.len()])
                        .collect(),
                );
            }
            if case % 2 == 0 {
                compact_tokens.push("abababab".to_string());
            }

            let expected = reference_best_content_line(&source, &compact_tokens)
                .map(|(score, index, line)| (score, index, line.to_string()));
            let actual = best_content_line(&source, &compact_tokens)
                .map(|(score, index, line)| (score, index, line.to_string()));
            assert_eq!(actual, expected, "differential case {case}");
        }
    }

    #[test]
    fn matching_line_scans_each_compact_line_once_for_all_tokens() {
        // Every token misses the exact substring path, so all three need the
        // same line's trigram membership. Count source visits, not elapsed time.
        let source = "abcdefghij\nklmnopqrst";
        let tokens = vec!["abcxxx".into(), "defxxx".into(), "klmxxx".into()];
        MATCHING_LINE_TRIGRAM_VISITS.with(|count| count.set(0));
        assert_eq!(
            best_content_line(source, &tokens),
            Some((2, 0, "abcdefghij"))
        );
        assert_eq!(MATCHING_LINE_TRIGRAM_VISITS.with(|count| count.get()), 16);

        MATCHING_LINE_TRIGRAM_VISITS.with(|count| count.set(0));
        assert_eq!(
            best_content_line("abcdefghij", &["abc".into()]).unwrap().0,
            12
        );
        assert_eq!(MATCHING_LINE_TRIGRAM_VISITS.with(|count| count.get()), 0);
    }

    #[test]
    fn matching_line_prunes_only_lines_that_cannot_win() {
        let source = "target_name matching\nother unrelated lines\nmore unrelated lines";
        let tokens = vec!["targetname".into(), "matching".into()];
        let prepared = MatchingSource::new(source);
        MATCHING_LINE_TRIGRAM_VISITS.with(|count| count.set(0));
        assert_eq!(
            prepared.best_line(source, &tokens),
            Some((72, 0, "target_name matching"))
        );
        assert_eq!(MATCHING_LINE_TRIGRAM_VISITS.with(|count| count.get()), 0);

        let source = "abc\nabcdefghijklmnopqrstuvwx\nunrelated";
        let tokens = vec!["abc".into(), "defghijklmnopqrstuvwxzzz".into()];
        let prepared = MatchingSource::new(source);
        MATCHING_LINE_TRIGRAM_VISITS.with(|count| count.set(0));
        assert_eq!(
            prepared.best_line(source, &tokens),
            Some((31, 1, "abcdefghijklmnopqrstuvwx"))
        );
        assert_eq!(MATCHING_LINE_TRIGRAM_VISITS.with(|count| count.get()), 23);
    }

    #[test]
    fn matching_line_preparation_reuses_different_queries_and_observes_edits() {
        let cache = MatchingSourceCache::new(1024 * 1024);
        let source = "fn alpha_beta() {}\r\n// café 中中中 abcabc\r\nfn second_alpha() {}\n";
        let prepared = cache.prepare(source);
        MATCHING_LINE_TRIGRAM_VISITS.with(|count| count.set(0));
        for query in [
            "alpha beta",
            "café abcxxx",
            "中中中 missing",
            "abcabcxxx abcabcxxx",
        ] {
            let tokens = query
                .split_whitespace()
                .map(str::to_string)
                .collect::<Vec<_>>();
            assert_eq!(
                prepared.best_line(source, &tokens),
                reference_best_content_line(source, &tokens)
            );
        }
        assert!(MATCHING_LINE_TRIGRAM_VISITS.with(|count| count.get()) > 0);
        MATCHING_LINE_TRIGRAM_VISITS.with(|count| count.set(0));
        let again = cache.prepare(source);
        assert!(Arc::ptr_eq(&prepared, &again));
        again.best_line(source, &["newxxx".into()]);
        assert_eq!(
            MATCHING_LINE_TRIGRAM_VISITS.with(|count| count.get()),
            0,
            "a new query must reuse each line's trigram membership"
        );
        let changed = source.replace("alpha_beta", "fresh_value");
        let fresh = cache.prepare(&changed);
        assert!(!Arc::ptr_eq(&prepared, &fresh));
        assert_eq!(cache.preparations.load(Ordering::Relaxed), 2);
        let project = tempfile::tempdir().unwrap();
        let file = project.path().join("fresh.rs");
        fs::write(&file, "// before\nfn alpha_beta() {}\n").unwrap();
        assert_eq!(
            matching_line_from_source(&file, "alpha_beta", None),
            Some((1, "fn alpha_beta() {}".into()))
        );
        fs::write(&file, "fn alpha_beta() {}\n// after\n").unwrap();
        assert_eq!(
            matching_line_from_source(&file, "alpha_beta", None),
            Some((0, "fn alpha_beta() {}".into()))
        );
    }

    #[test]
    fn matching_line_preparation_single_flights_and_bounds_retained_bytes() {
        let cache = MatchingSourceCache::new(1024 * 1024);
        let source = "abcdefghij\nklmnopqrst";
        thread::scope(|scope| {
            let handles = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        let prepared = cache.prepare(source);
                        assert_eq!(
                            prepared.best_line(source, &["abcxxx".into()]),
                            Some((1, 0, "abcdefghij"))
                        );
                        prepared
                    })
                })
                .collect::<Vec<_>>();
            let prepared = handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>();
            assert!(prepared.iter().all(|item| Arc::ptr_eq(item, &prepared[0])));
        });
        assert_eq!(cache.preparations.load(Ordering::Relaxed), 1);
        assert!(cache.state.lock().bytes <= 1024 * 1024);
        let tiny = MatchingSourceCache::new(1);
        let retained = tiny.prepare(source);
        assert_eq!(
            retained.best_line(source, &["klmxxx".into()]),
            Some((1, 1, "klmnopqrst"))
        );
        assert!(tiny.state.lock().entries.is_empty());
        assert_eq!(tiny.state.lock().bytes, 0);
        tiny.prepare(source);
        assert_eq!(tiny.preparations.load(Ordering::Relaxed), 2);
    }

    #[test]
    #[ignore = "micro-benchmark comparing source-line trigram scans with the indexed scorer"]
    fn matching_line_trigram_scan_benchmark() {
        use std::hint::black_box;
        use std::time::Instant;

        let compact_tokens = [
            "authentication",
            "discovery",
            "configuration",
            "background",
            "watchdog",
            "scheduler",
            "workspace",
            "candidate",
            "resolver",
            "integration",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
        let source = (0..2_000)
            .map(|line_index| {
                if line_index % 25 == 0 {
                    let prefix = format!("record_{line_index}_");
                    format!("{prefix}{}", "x".repeat(5_000 - prefix.len()))
                } else {
                    format!(
                        "The request handler keeps a stable summary for result {line_index} and updates the saved record."
                    )
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(source.lines().count(), 2_000);
        assert!(source.lines().any(|line| line.len() == 5_000));
        assert_eq!(
            best_content_line(&source, &compact_tokens).map(|(score, index, line)| (
                score,
                index,
                line.to_string()
            )),
            reference_best_content_line(&source, &compact_tokens).map(|(score, index, line)| (
                score,
                index,
                line.to_string()
            )),
            "benchmark implementations must select the same line and score"
        );

        let iterations = 3;
        let old_started = Instant::now();
        for _ in 0..iterations {
            black_box(reference_best_content_line(
                black_box(&source),
                black_box(&compact_tokens),
            ));
        }
        let old_elapsed = old_started.elapsed();

        let new_started = Instant::now();
        for _ in 0..iterations {
            black_box(best_content_line(
                black_box(&source),
                black_box(&compact_tokens),
            ));
        }
        let new_elapsed = new_started.elapsed();
        eprintln!(
            "2,000 lines (80 x 5,000 chars), 10-token prose query, {iterations} iterations: old={old_elapsed:?}, new={new_elapsed:?}"
        );
    }

    #[test]
    fn lexical_matching_line_text_includes_location_and_source_line() {
        let project_root = Path::new("/project");
        let results = vec![HybridResult {
            file: PathBuf::from("/project/src/transform-mode.ts"),
            name: "transform-mode".to_string(),
            kind: SymbolKind::FileSummary,
            start_line: 7,
            end_line: 7,
            exported: false,
            snippet: "export function resolveTransformMode() {".to_string(),
            score: 0.75,
            source: "lexical",
            semantic_score: None,
            lexical_score: Some(0.75),
            hybrid_boosted: false,
            exact: false,
            textual_evidence: false,
            fusion_score: 0.0,
        }];

        let text = format_semantic_text(&results, project_root, false, false, None);

        assert!(text.contains("src/transform-mode.ts:8 [lexical match]"));
        assert!(text.contains("export function resolveTransformMode() {"));
    }

    #[test]
    fn lexical_winner_with_semantic_symbol_keeps_its_location_and_preview() {
        let project = tempfile::tempdir().unwrap();
        let file = project.path().join("watchdog.rs");
        std::fs::write(
            &file,
            "// background task watchdog\n\npub fn kill_expired_task() {\n    terminate_child();\n}\n",
        )
        .unwrap();
        // Fusion can choose the lexical lane for a file for which the semantic
        // lane supplied a real symbol. That symbol must not become a bare path.
        let mut results = vec![HybridResult {
            file,
            name: "kill_expired_task".into(),
            kind: SymbolKind::Function,
            start_line: 2,
            end_line: 4,
            exported: true,
            score: 0.1,
            source: "lexical",
            semantic_score: Some(0.01),
            lexical_score: Some(0.8),
            hybrid_boosted: true,
            exact: false,
            textual_evidence: false,
            fusion_score: 0.1,
            snippet: String::new(),
        }];
        enrich_snippets_from_source(&mut results, project.path());
        let text = format_semantic_text(&results, project.path(), false, false, None);
        assert!(
            text.contains("kill_expired_task [function] lines 3-5"),
            "{text}"
        );
        assert!(text.contains("terminate_child();"), "{text}");
        assert!(text.contains("[lexical match]"), "{text}");
    }

    #[test]
    fn watchdog_mock_embedding_scores_depend_on_native_separators() {
        let project = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(project.path()).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let file = root.join("src/watchdog.rs");
        std::fs::write(&file, "// The bash watchdog stops background tasks when their time budget expires.\n\npub fn kill_expired_task() {\n    terminate_child();\n}\n").unwrap();
        let mock_vector = |text: &str| {
            blake3::hash(format!("views-semantic-mock\u{0}{text}").as_bytes()).as_bytes()[..8]
                .iter()
                .map(|byte| f32::from(*byte) / 255.0 - 0.5)
                .collect::<Vec<_>>()
        };
        let query = mock_vector(
            "how does the bash watchdog kill a background task that exceeded its timeout",
        );
        // For this fixture, slashes occur only in the embedding's relative
        // path, not its body or doc. Emulate both native path separators while
        // keeping chunk kinds, source bytes, and the mock model unchanged.
        for (separator, expected_kind) in
            [('/', SymbolKind::Function), ('\\', SymbolKind::FileSummary)]
        {
            let index = SemanticIndex::build(
                &root,
                &[file.clone()],
                &mut |texts: Vec<String>| {
                    Ok(texts
                        .iter()
                        .map(|text| {
                            mock_vector(
                                &text.replace('\\', "/").replace('/', &separator.to_string()),
                            )
                        })
                        .collect())
                },
                64,
            )
            .unwrap();
            let hits = index.search(&query, 100);
            eprintln!("mock separator={separator:?}, watchdog hits={hits:#?}");
            assert_eq!(hits[0].kind, expected_kind, "{hits:#?}");
            assert!(hits.iter().any(|hit| hit.name == "kill_expired_task"));
        }
    }

    fn rank_prose_identifier_fixture(
        query: &str,
        files: &[(&str, &str)],
        semantic_file: &str,
    ) -> Vec<HybridResult> {
        let project = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(project.path()).unwrap();
        for (name, source) in files {
            std::fs::write(root.join(name), source).unwrap();
        }
        let ctx = test_context(&root);
        install_ready_search_index(&ctx, &root);
        let semantic = SemanticResult {
            file: root.join(semantic_file),
            name: "answer".into(),
            qualified_name: None,
            kind: SymbolKind::Function,
            start_line: 1,
            end_line: 1,
            exported: false,
            snippet: String::new(),
            score: 0.9,
            rank_score: 0.9,
            cap_protected: false,
            source: "semantic",
        };
        let extensions = crate::commands::semantic_search::planner::install_defaults();
        let raw = extensions::RawQuery::new(query);
        let (shape, facts) = extensions.classify(&raw);
        assert_eq!(shape, SearchShape::NaturalLanguage);
        let mut plan = extensions.plan(
            &shape,
            &facts,
            &extensions::Readiness::new(true, true, true),
        );
        plan.exact_input = Some(crate::search_b2::router::exact_input(&raw, shape, &facts));
        run_engine_ranking(
            "prose-identifier-fixture",
            &ctx,
            &root,
            query,
            query,
            false,
            vec![semantic],
            paging::parse_public_page_request(&serde_json::json!({"topK": 50})).unwrap(),
            extensions,
            &plan,
            None,
            None,
        )
        .unwrap()
        .results
    }

    #[test]
    fn prose_identifier_lane_agreement_beats_definition_and_repeated_mentions() {
        let ranked = rank_prose_identifier_fixture(
            "harness daemon socket thread run_subc_mode_for_test drops result asserts unexplained",
            &[
                ("answer.rs", "// harness daemon socket thread drops result asserts\nfn detach() { run_subc_mode_for_test(); }\n"),
                ("definition.rs", "pub fn run_subc_mode_for_test() {}\n"),
                ("mentions.rs", "// run_subc_mode_for_test run_subc_mode_for_test run_subc_mode_for_test\n"),
            ],
            "answer.rs",
        );
        assert!(ranked[0].file.ends_with("answer.rs"), "{ranked:?}");
    }

    #[test]
    fn prose_identifier_product_word_does_not_make_a_lockfile_exact() {
        let ranked = rank_prose_identifier_fixture(
            "how is structured GitHub resource reading enabled by user configuration",
            &[
                (
                    "answer.rs",
                    "// structured GitHub resource reading enabled user configuration\nfn read_config() {}\n",
                ),
                (
                    "Cargo.lock",
                    "# https://GitHub.example/ https://GitHub.example/ https://GitHub.example/\n",
                ),
                (
                    "unrelated.rs",
                    "// GitHub GitHub GitHub GitHub GitHub\nfn unrelated() {}\n",
                ),
            ],
            "answer.rs",
        );
        assert!(ranked[0].file.ends_with("answer.rs"), "{ranked:?}");
        assert!(ranked
            .iter()
            .filter(|result| result.file.ends_with("Cargo.lock"))
            .all(|result| !result.exact));
    }

    #[test]
    fn prose_identifier_declaration_request_still_puts_the_definition_first() {
        let ranked = rank_prose_identifier_fixture(
            "where is worker_mode defined for the daemon handshake",
            &[
                ("definition.rs", "pub fn worker_mode() {}\n"),
                (
                    "caller.rs",
                    "// daemon handshake\nfn run() { worker_mode(); }\n",
                ),
            ],
            "caller.rs",
        );
        assert!(ranked[0].file.ends_with("definition.rs"), "{ranked:?}");
        assert!(ranked[0].textual_evidence);
        assert!(!ranked[0].exact);
    }

    #[test]
    fn prose_identifier_qualified_external_code_names_keep_exact_recovery() {
        let ranked = rank_prose_identifier_fixture(
            "daemon socket ConnectionReset ConnectionAborted Windows terminated EOF",
            &[
                (
                    "answer.rs",
                    "fn lost() { let kind = std::io::ErrorKind::ConnectionReset; }\n",
                ),
                (
                    "other.rs",
                    "// daemon socket Windows terminated EOF\nfn other() {}\n",
                ),
            ],
            "other.rs",
        );
        assert!(ranked[0].file.ends_with("answer.rs"), "{ranked:?}");
        assert!(ranked[0].textual_evidence);
        assert!(!ranked[0].exact);
    }

    #[test]
    fn prose_identifier_code_reference_excludes_comments_strings_and_prefixes() {
        let project = tempfile::tempdir().unwrap();
        let mut parser = crate::parser::FileParser::new();
        for (index, source, expected) in [
            (
                0,
                "fn f() { let kind = std::io::ErrorKind::ConnectionReset; }",
                true,
            ),
            (1, "use sdk::ConnectionReset;", true),
            (2, "// io::ErrorKind::ConnectionReset\nfn f() {}", false),
            (
                3,
                "fn f() { let text = \"io::ErrorKind::ConnectionReset\"; }",
                false,
            ),
            (4, "fn f() { let kind = sdk::ConnectionResetExtra; }", false),
        ] {
            let path = project.path().join(format!("case_{index}.rs"));
            std::fs::write(&path, source).unwrap();
            assert_eq!(
                identifier_has_code_reference(&path, "ConnectionReset", &mut parser),
                expected,
                "{source}"
            );
        }
    }

    #[test]
    fn higher_scoring_file_summary_does_not_hide_lexical_winner_symbol() {
        let project = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(project.path()).unwrap();
        let file = root.join("watchdog.rs");
        std::fs::write(
            &file,
            "// The bash watchdog stops background tasks when their time budget expires.\n\npub fn kill_expired_task() {\n    terminate_child();\n}\n",
        )
        .unwrap();
        let ctx = test_context(&root);
        install_ready_search_index(&ctx, &root);
        let summary = SemanticResult {
            file: file.clone(),
            name: "watchdog".into(),
            qualified_name: None,
            kind: SymbolKind::FileSummary,
            start_line: 0,
            end_line: 0,
            exported: false,
            snippet: String::new(),
            score: 0.02,
            rank_score: 0.02,
            cap_protected: false,
            source: "semantic",
        };
        let symbol = SemanticResult {
            name: "kill_expired_task".into(),
            kind: SymbolKind::Function,
            start_line: 2,
            end_line: 4,
            exported: true,
            score: 0.01,
            rank_score: 0.01,
            ..summary.clone()
        };
        let extensions = crate::commands::semantic_search::planner::install_defaults();
        for (query, textual_evidence) in [
            (
                "how does the bash watchdog kill a background task that exceeded its timeout",
                false,
            ),
            (
                "The bash watchdog stops background tasks when their time budget expires.",
                true,
            ),
        ] {
            let plan = split_query_plan(
                extensions,
                query,
                &extensions::Readiness::new(false, true, true),
            );
            let serve = |semantic| {
                run_engine_ranking(
                    "summary-preview-test",
                    &ctx,
                    &root,
                    query,
                    query,
                    false,
                    semantic,
                    paging::parse_public_page_request(&serde_json::json!({"topK": 10})).unwrap(),
                    extensions,
                    &plan,
                    None,
                    None,
                )
                .unwrap()
            };
            let summary_only = serve(vec![summary.clone()]);
            let mut with_symbol = serve(vec![summary.clone(), symbol.clone()]);
            assert_eq!(with_symbol.results.len(), 1);
            assert_eq!(with_symbol.results[0].textual_evidence, textual_evidence);
            assert!(!with_symbol.results[0].exact);
            if !textual_evidence {
                assert_eq!(with_symbol.results[0].source, "lexical");
            }
            assert_eq!(with_symbol.results[0].file, file);
            assert_eq!(with_symbol.results[0].semantic_score, Some(0.02));
            assert_eq!(with_symbol.results[0].score, summary_only.results[0].score);
            assert_eq!(
                with_symbol.structured_content,
                summary_only.structured_content
            );
            enrich_snippets_from_source(&mut with_symbol.results, &root);
            let text = format_semantic_text(&with_symbol.results, &root, false, false, None);
            assert!(
                text.contains("kill_expired_task [function] lines 3-5"),
                "{text}"
            );
            assert!(text.contains("terminate_child();"), "{text}");
        }
    }

    #[test]
    fn windows_path_spellings_keep_lexical_winner_semantic_symbol_preview() {
        // Plain strings exercise the Windows comparison even on Unix hosts.
        // The lexical winner and the views symbol refer to one file, but a
        // verbatim prefix makes their PathBuf keys unequal on Windows too.
        for (semantic_path, lexical_path) in [
            (r"C:\r\src/watchdog.rs", r"C:\r\src\watchdog.rs"),
            (r"\\?\C:\r\src/watchdog.rs", r"\\?\C:\r\src\watchdog.rs"),
            (r"\\?\C:\r\src\watchdog.rs", r"C:\r\src\watchdog.rs"),
            (r"C:\r\src\watchdog.rs", r"\\?\C:\r\src\watchdog.rs"),
            (r"\\?\c:\r\src/watchdog.rs", r"C:\r\src\watchdog.rs"),
        ] {
            let mut symbol = long_line_result(0, "    terminate_child();".into());
            symbol.file = PathBuf::from(semantic_path);
            symbol.name = "kill_expired_task".into();
            symbol.kind = SymbolKind::Function;
            symbol.start_line = 2;
            symbol.end_line = 4;
            symbol.source = "semantic";
            symbol.semantic_score = Some(0.01);
            let original = symbol.clone();
            let mut metadata = HashMap::from([(symbol.file.clone(), symbol)]);
            let unrelated = long_line_result(1, String::new());
            metadata.insert(unrelated.file.clone(), unrelated.clone());

            for different_file in [r"C:\r\other\watchdog.rs", r"C:\r\src\retry.rs"] {
                assert!(
                    take_windows_semantic_preview(&mut metadata, Path::new(different_file))
                        .is_none()
                );
                assert_eq!(metadata.len(), 2);
            }

            let mut preview = take_windows_semantic_preview(&mut metadata, Path::new(lexical_path))
                .unwrap_or_else(|| {
                    panic!("semantic preview lookup missed {semantic_path:?} for {lexical_path:?}")
                });
            // Ranking still chose lexical; attaching the symbol only changes
            // presentation, not either lane's path or the ranked score.
            preview.source = "lexical";
            assert_eq!(preview.file, original.file);
            assert_eq!(preview.semantic_score, original.semantic_score);
            assert_eq!(metadata.len(), 1);
            assert!(metadata.contains_key(&unrelated.file));
            let text = format_semantic_text(&[preview], Path::new(r"C:\r"), false, false, None);
            assert!(
                text.contains("kill_expired_task [function] lines 3-5"),
                "{text}"
            );
            assert!(text.contains("terminate_child();"), "{text}");
            assert!(text.contains("[lexical match]"), "{text}");
        }
    }

    fn long_line_result(index: usize, snippet: String) -> HybridResult {
        HybridResult {
            file: PathBuf::from(format!("/project/data/census_{index:03}.json")),
            name: format!("census_{index:03}"),
            kind: SymbolKind::FileSummary,
            start_line: 0,
            end_line: 0,
            exported: false,
            snippet,
            score: 0.5,
            source: "lexical",
            semantic_score: None,
            lexical_score: Some(0.5),
            hybrid_boosted: false,
            exact: false,
            textual_evidence: false,
            fusion_score: 0.0,
        }
    }

    #[test]
    fn matching_line_of_a_single_line_json_file_is_a_window_around_the_match() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("inventory.json");
        let line = format!(
            "{{\"entries\": [\"{}\", \"calls open_task_artifact(paths, artifact)\", \"{}\"]}}",
            "a".repeat(200_000),
            "b".repeat(200_000)
        );
        std::fs::write(&file, &line).expect("write single-line fixture");

        let (line_index, text) =
            matching_line_from_source(&file, "open_task_artifact(", None).expect("matching line");

        assert_eq!(line_index, 0);
        assert!(
            text.contains("open_task_artifact(paths, artifact)"),
            "{text}"
        );
        assert!(
            text.ends_with(snippet_bounds::SNIPPET_LINE_TRUNCATED_MARKER),
            "{text}"
        );
        assert!(
            text.chars().count()
                <= snippet_bounds::SNIPPET_LINE_MAX_CHARS
                    + snippet_bounds::SNIPPET_LINE_TRUNCATED_MARKER
                        .chars()
                        .count(),
            "{} chars",
            text.chars().count()
        );
    }

    #[test]
    fn rendered_snippet_lines_are_capped_at_the_grep_line_limit() {
        let results = vec![long_line_result(0, "x".repeat(100_000))];

        let text = format_semantic_text(&results, Path::new("/project"), false, false, None);

        assert!(text.len() < 1_000, "{} bytes", text.len());
        assert!(text.contains(&format!(
            "{}{}",
            "x".repeat(snippet_bounds::SNIPPET_LINE_MAX_CHARS),
            snippet_bounds::SNIPPET_LINE_TRUNCATED_MARKER
        )));
    }

    #[test]
    fn result_text_stops_at_the_byte_budget_and_says_how_to_narrow() {
        let results = (0..20)
            .map(|index| long_line_result(index, format!("line of result {index:03}")))
            .collect::<Vec<_>>();

        let text = format_result_sections_within_budget(&results, Path::new("/project"), None, 200);

        assert!(
            text.contains("data/census_000.json:1 [lexical match]"),
            "{text}"
        );
        assert!(!text.contains("census_019"), "{text}");
        let (sections, trailer) = text
            .split_once("\n\n(Output reached the 200-byte limit after ")
            .expect("cut trailer");
        assert!(sections.len() <= 200, "{} bytes", sections.len());
        assert!(trailer.contains(" of 20 results"), "{trailer}");
        assert!(
            trailer.contains("Narrow the query or lower topK"),
            "{trailer}"
        );

        let uncut =
            format_result_sections_within_budget(&results, Path::new("/project"), None, usize::MAX);
        assert!(uncut.contains("census_019"));
        assert!(!uncut.contains("Output reached"));
    }

    #[test]
    fn list_body_budget_search_envelope_uses_the_existing_renderer_count() {
        let results: Vec<_> = (0..500)
            .map(|index| long_line_result(index, "snippet ".repeat(100)))
            .collect();
        let (text, shown) =
            format_ranked_text_counted(&results, Path::new("/project"), false, true, None, None);
        assert!(shown > 0 && shown < results.len());
        assert!(text.len() < crate::tool_output::LIST_BODY_BYTES + 1024);
        let mut extras = serde_json::Map::new();
        extras.insert("rendered_results".into(), serde_json::json!(shown));
        crate::list_surfaces::search::attach_projected_search_envelope(
            &mut extras,
            &ListEnvelope::new(
                results.len(),
                Total::Exact(1000),
                Unit::Results,
                vec![Reason::Cap],
                crate::list_surfaces::search::SEARCH_NARROW,
            ),
        );
        let request: RawRequest =
            serde_json::from_value(serde_json::json!({"id":"budget","command":"semantic_search"}))
                .unwrap();
        let response = search_response(
            &request,
            SearchResponseParts {
                query: "snippet",
                interpreted_as: "lexical",
                query_kind: "literal",
                semantic_status: "ready",
                status: "ready",
                complete: true,
                text,
                results: results.iter().map(result_to_json).collect(),
                more_available: false,
                engine_capped: false,
                fully_degraded: false,
                warnings: Vec::new(),
                extras,
            },
        );
        assert_eq!(response.data["results_list_envelope"]["shown"], shown);
        assert_eq!(response.data["results_list_envelope"]["reason"], "budget");
        assert_eq!(
            response.data["results"].as_array().unwrap().len(),
            500,
            "native results stay complete"
        );
        let text = crate::subc_format::format_response("search", &response, false);
        assert!(text.len() < crate::tool_output::TEXT_LIMIT);
        assert!(text.ends_with(&format!(
            "shown {shown} of 1000 results (budget) · narrow: offset, topK, path, includeTests"
        )));
        assert!(!text.contains("[output cut at"));
    }

    #[test]
    fn file_summary_text_uses_summary_location_instead_of_line_range() {
        let project_root = Path::new("/project");
        let results = vec![HybridResult {
            file: PathBuf::from("/project/src/index.ts"),
            name: "index".to_string(),
            kind: SymbolKind::FileSummary,
            start_line: 0,
            end_line: 0,
            exported: false,
            snippet: String::new(),
            score: 0.75,
            source: "semantic",
            semantic_score: Some(0.75),
            lexical_score: None,
            hybrid_boosted: false,
            exact: false,
            textual_evidence: false,
            fusion_score: 0.0,
        }];

        let text = format_semantic_text(&results, project_root, false, false, None);

        // File-summary rows show "[file summary]" with no line range, and no
        // longer leak the internal score/source.
        assert!(text.contains("index [file summary]"));
        assert!(!text.contains("lines 1-1"));
        assert!(!text.contains("score"));
        assert!(!text.contains("source semantic"));
    }

    /// A symbol hit whose `file` points at a real on-disk file with `body_lines`
    /// lines starting at line 0, so enrich_snippets_from_source can read it. The
    /// stored `snippet` is left empty on purpose — enrichment fills it from disk.
    fn write_symbol_hit(
        dir: &Path,
        file_name: &str,
        name: &str,
        body_lines: usize,
    ) -> HybridResult {
        let path = dir.join(file_name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create symbol parent");
        }
        let body = (0..body_lines)
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&path, &body).expect("write symbol file");
        snippet_hit(
            path,
            name,
            SymbolKind::Function,
            0,
            body_lines.saturating_sub(1) as u32,
            0.5,
        )
    }

    fn snippet_hit(
        file: PathBuf,
        name: &str,
        kind: SymbolKind,
        start_line: u32,
        end_line: u32,
        score: f32,
    ) -> HybridResult {
        HybridResult {
            file,
            name: name.to_string(),
            kind,
            start_line,
            end_line,
            exported: false,
            snippet: String::new(),
            score,
            source: "semantic",
            semantic_score: Some(score),
            lexical_score: None,
            hybrid_boosted: false,
            exact: false,
            textual_evidence: false,
            fusion_score: 0.0,
        }
    }

    #[test]
    fn bounded_snippet_enrichment_matches_full_read_reference() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("mid.rs");
        std::fs::write(
            &path,
            "preamble one\npreamble two\n\n/// Explains target.\n#[inline]\nfn target() {\n    work();\n}\nmarker after required range\n",
        )
        .expect("write fixture");
        let hit = snippet_hit(
            path,
            "target",
            SymbolKind::Function,
            5,
            7,
            HIGH_CONFIDENCE_COSINE_FLOOR,
        );
        let mut bounded = vec![hit.clone()];
        let mut reference = vec![hit];

        let bounded_incomplete = enrich_snippets_from_source(&mut bounded, dir.path());
        let reference_incomplete =
            enrich_snippets_from_source_reference(&mut reference, dir.path(), None);

        assert_eq!(bounded[0].snippet, reference[0].snippet);
        assert_eq!(bounded_incomplete, reference_incomplete);
        assert!(bounded[0].snippet.contains("Explains target"));
        assert!(bounded[0].snippet.contains(RANK0_FULL_SYMBOL_NOTICE));
    }

    #[test]
    fn stage2_sparse_symbol_render_matches_full_vector() {
        let root = tempfile::tempdir().unwrap();
        for (docs, body, tail) in [(600, 300, 2), (3, 400, 0), (2, 4, 0)] {
            let mut full = vec!["prior code".to_string(); 20_000];
            full.extend((0..docs).map(|at| {
                if at % 2 == 0 {
                    format!("/// doc {at}")
                } else {
                    "#[inline]".to_string()
                }
            }));
            let start = full.len();
            full.extend((0..body).map(|at| format!("body {at}")));
            let end = full.len() - 1;
            full.extend((0..tail).map(|_| "neighbor".to_string()));
            let hit = snippet_hit(
                root.path().join("target.rs"),
                "target",
                SymbolKind::Function,
                start as u32,
                end as u32,
                HIGH_CONFIDENCE_COSINE_FLOOR,
            );
            let symbol = symbol_from_result(&hit);
            let plan = SnippetReadPlan {
                fixed_last_line: Some(end),
                summary_nonempty_lines: 0,
                ranges: vec![start..(start + 20).min(end + 1)],
                doc_targets: vec![start],
            };
            let text = full.join("\n");
            let sparse = bounded_snippet_lines_from(&mut text.as_bytes(), plan).unwrap();
            assert!(
                sparse.text.len() <= RANK0_FULL_SNIPPET_MAX_LINES + 20,
                "retained {} lines",
                sparse.text.len()
            );
            let expected = render_rank0_symbol_snippet(&hit, &full, None, Some(&symbol));
            let actual = render_rank0_symbol_snippet(&hit, &sparse, None, Some(&symbol));
            assert_eq!(actual.content, expected.content);
            assert_eq!(actual.status, expected.status);
        }
    }

    #[test]
    fn stage2_matching_line_windows_match_whole_text() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("source.rs");
        let sources = [
            "head\r\nfn snake_case() {}\r\nlast needle é\r".to_string(),
            format!("head\n{}\tneedle\nother\n", "é".repeat(40_000)),
            "first\npartial nee match\nfinal\n".to_string(),
        ];
        for source in sources {
            fs::write(&file, &source).unwrap();
            for query in ["needle", "snake_case", "last needle", "unmatched", "é", ""] {
                for range in [
                    None,
                    Some(SymbolOffsetRange {
                        start: source.len().saturating_sub(2),
                        end: source.len(),
                    }),
                ] {
                    assert_eq!(
                        matching_line_streamed(&file, query, range).unwrap(),
                        matching_line_in_text(&source, query, range),
                        "query={query:?}, range={range:?}"
                    );
                }
            }
        }
        fs::write(&file, b"needle\ninvalid\xff").unwrap();
        assert_eq!(matching_line_streamed(&file, "needle", None).unwrap(), None);
    }

    #[test]
    fn bounded_snippet_reader_stops_before_later_marker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("bounded.rs");
        std::fs::write(&path, "line0\nline1\nline2\nmarker-must-not-be-read\n")
            .expect("write fixture");
        let plan = SnippetReadPlan {
            fixed_last_line: Some(2),
            summary_nonempty_lines: 0,
            ranges: vec![0..3],
            ..Default::default()
        };

        let lines = read_bounded_snippet_lines(&path, plan).expect("bounded read");

        assert_eq!(
            lines.iter().map(String::as_str).collect::<Vec<_>>(),
            vec!["line0", "line1", "line2"]
        );
    }

    #[test]
    fn bounded_snippet_reader_preserves_valid_text_and_replaces_invalid_utf8_in_range() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("invalid-tail.rs");
        std::fs::write(&path, b"line0\nline1\nbefore\xffafter\nlater\xff\n")
            .expect("write fixture");

        let mut valid_prefix = vec![snippet_hit(
            path.clone(),
            "prefix",
            SymbolKind::Function,
            0,
            1,
            0.5,
        )];
        let valid_incomplete = enrich_snippets_from_source(&mut valid_prefix, dir.path());
        assert_eq!(valid_prefix[0].snippet, "line0\nline1");
        assert!(!valid_incomplete);

        let mut invalid_range = vec![snippet_hit(
            path,
            "invalid",
            SymbolKind::Function,
            0,
            2,
            0.5,
        )];
        let invalid_incomplete = enrich_snippets_from_source(&mut invalid_range, dir.path());
        assert_eq!(invalid_range.len(), 1);
        assert_eq!(
            invalid_range[0].snippet,
            "line0\nline1\nbefore\u{fffd}after"
        );
        assert!(!invalid_incomplete);
    }

    #[test]
    fn file_summary_and_symbol_share_one_bounded_file_plan() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("shared.rs");
        std::fs::write(
            &path,
            "\nsummary one\n\nfn target() {\n}\nsummary two\nsummary three\nmarker after requirements\n",
        )
        .expect("write fixture");
        let symbol = snippet_hit(path.clone(), "target", SymbolKind::Function, 3, 4, 0.5);
        let mut summary = snippet_hit(path, "shared.rs", SymbolKind::FileSummary, 0, 0, 0.5);
        summary.snippet = "persisted summary".to_string();
        let original = vec![symbol, summary];
        let (plans, _) = snippet_read_plans(&original, dir.path(), None);
        assert_eq!(plans.len(), 1, "same-file hits must share one read plan");

        let mut bounded = original.clone();
        let mut reference = original;
        let bounded_incomplete = enrich_snippets_from_source(&mut bounded, dir.path());
        let reference_incomplete =
            enrich_snippets_from_source_reference(&mut reference, dir.path(), None);

        assert_eq!(bounded[0].snippet, reference[0].snippet);
        assert_eq!(bounded[1].snippet, reference[1].snippet);
        assert_eq!(bounded_incomplete, reference_incomplete);
    }

    #[test]
    fn rows_omit_score_and_source() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut results = vec![write_symbol_hit(dir.path(), "a.rs", "foo", 2)];
        let incomplete = enrich_snippets_from_source(&mut results, dir.path());
        let text = format_semantic_text(&results, dir.path(), false, incomplete, None);
        assert!(text.contains("foo [function] lines 1-2"));
        assert!(!text.contains("score"));
        assert!(!text.contains("source"));
    }

    #[test]
    fn reply_catalog_search_snippets_point_to_zoom() {
        let dir = tempfile::tempdir().unwrap();
        let mut results = vec![write_symbol_hit(dir.path(), "aft_zoom.rs", "aft_zoom", 30)];
        let incomplete = enrich_snippets_from_source(&mut results, dir.path());
        assert!(incomplete);
        aft_base::host_tool_names::for_each_reply_catalog(|catalog, bare| {
            let zoom = if bare { "zoom" } else { "aft_zoom" };
            let text = format_semantic_text(&results, dir.path(), false, incomplete, None);
            assert!(
                text.contains(&format!(
                    "Zoom any result for full source: {zoom} <file> <symbol>."
                )),
                "{catalog}: {text}"
            );
            assert!(
                text.contains("aft_zoom.rs") && text.contains("aft_zoom [function]"),
                "{catalog}: {text}"
            );
        });
    }

    #[test]
    fn snippets_are_rank_tiered_top_three_only_from_source() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Five hits, each a 30-line body, in distinct files so grouping does not
        // merge them. Rank order = vector order (already sorted). Budgets:
        // rank 0 = 20 lines (+10 more lines), ranks 1-2 = 5 lines (+25 more
        // lines), rank 3+ = header only.
        let mut results: Vec<HybridResult> = (0..5)
            .map(|i| write_symbol_hit(dir.path(), &format!("f{i}.rs"), &format!("fn{i}"), 30))
            .collect();
        let incomplete = enrich_snippets_from_source(&mut results, dir.path());
        assert!(incomplete);
        let text = format_semantic_text(&results, dir.path(), false, incomplete, None);

        assert!(text.contains("fn0 [function]"));
        // "lines" wording is load-bearing (vs "+N more" reading as results).
        assert!(text.contains("+10 more lines"));
        assert!(text.contains("+25 more lines"));
        // Rank 0 genuinely shows MORE than ranks 1-2 (gradient not inverted).
        let body_lines =
            |r: &HybridResult| r.snippet.lines().filter(|l| l.starts_with("line")).count();
        assert_eq!(body_lines(&results[0]), 20);
        assert_eq!(body_lines(&results[1]), 5);
        // Ranks 3,4 → header only, no body lines.
        assert!(
            results[3].snippet.is_empty(),
            "rank 4+ must have no snippet"
        );
        assert!(
            results[4].snippet.is_empty(),
            "rank 4+ must have no snippet"
        );
        // Zoom hint present because snippets were withheld.
        assert!(text.contains("aft_zoom <file> <symbol>"));
    }

    #[test]
    fn high_confidence_rank0_expands_full_symbol_body() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut results = vec![write_symbol_hit(dir.path(), "full.rs", "full", 30)];
        results[0].semantic_score = Some(HIGH_CONFIDENCE_COSINE_FLOOR);
        results[0].score = HIGH_CONFIDENCE_COSINE_FLOOR;

        let incomplete = enrich_snippets_from_source(&mut results, dir.path());

        assert!(
            !incomplete,
            "full rank-0 symbol should not need a zoom hint"
        );
        assert!(results[0].snippet.contains("line29"));
        assert!(results[0].snippet.contains(RANK0_FULL_SYMBOL_NOTICE));
        assert!(!results[0].snippet.contains("+10 more lines"));
    }

    #[test]
    fn subfloor_rank0_keeps_preview_budget() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut results = vec![write_symbol_hit(dir.path(), "preview.rs", "preview", 30)];
        results[0].semantic_score = Some(HIGH_CONFIDENCE_COSINE_FLOOR - 0.01);
        results[0].score = HIGH_CONFIDENCE_COSINE_FLOOR - 0.01;

        let incomplete = enrich_snippets_from_source(&mut results, dir.path());

        assert!(incomplete);
        assert!(results[0].snippet.contains("line19"));
        assert!(!results[0].snippet.contains("line29"));
        assert!(results[0].snippet.contains("+10 more lines"));
    }

    #[test]
    fn test_support_rank0_never_full_expands() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut results = vec![write_symbol_hit(
            dir.path(),
            "fixtures/full.rs",
            "fixture",
            30,
        )];
        results[0].semantic_score = Some(0.99);
        results[0].score = 0.99;

        let incomplete = enrich_snippets_from_source(&mut results, dir.path());

        assert!(incomplete);
        assert!(!results[0].snippet.contains("line29"));
        assert!(results[0].snippet.contains("+10 more lines"));
    }

    #[test]
    fn rank0_large_container_renders_member_menu_without_full_notice() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("large.ts");
        let mut content = String::from(
            "class BigContainer {\n  methodOne(): number {\n    const visibleMethodBodyLine = 1;\n",
        );
        for i in 0..155 {
            content.push_str(&format!("    const filler{i} = {i};\n"));
        }
        content.push_str(
            "    return visibleMethodBodyLine;\n  }\n\n  methodTwo(): void {\n    console.log(\"second\");\n  }\n}\n",
        );
        std::fs::write(&path, content).expect("write large class");
        let ctx = test_context(dir.path());
        let symbols = ctx.provider().list_symbols(&path).expect("list symbols");
        let target = symbols
            .iter()
            .find(|symbol| symbol.name == "BigContainer")
            .expect("BigContainer symbol");
        let mut results = vec![HybridResult {
            file: path.clone(),
            name: "BigContainer".to_string(),
            kind: SymbolKind::Class,
            start_line: target.range.start_line,
            end_line: target.range.end_line,
            exported: false,
            snippet: String::new(),
            score: 0.99,
            source: "semantic",
            semantic_score: Some(0.99),
            lexical_score: None,
            hybrid_boosted: false,
            exact: false,
            textual_evidence: false,
            fusion_score: 0.0,
        }];

        let incomplete =
            enrich_snippets_from_source_with_context(&mut results, dir.path(), Some(&ctx));
        let snippet = &results[0].snippet;

        assert!(incomplete, "member menu is not a complete body");
        assert!(
            snippet.contains("member-signature menu; zoom a member for its body"),
            "large container should render a member menu: {snippet}"
        );
        assert!(
            snippet.contains("BigContainer.methodOne(): number"),
            "menu should include qualified method signatures: {snippet}"
        );
        assert!(
            !snippet.contains("visibleMethodBodyLine"),
            "menu must not include the class body: {snippet}"
        );
        assert!(
            !snippet.contains(RANK0_FULL_SYMBOL_NOTICE),
            "member menu must not claim the full symbol was shown: {snippet}"
        );

        let disabled_ctx = test_context(dir.path());
        disabled_ctx.update_config(|config| {
            config.disabled_tools.push("aft_zoom".to_string());
        });
        let mut disabled_results = vec![results[0].clone()];
        enrich_snippets_from_source_with_context(
            &mut disabled_results,
            dir.path(),
            Some(&disabled_ctx),
        );
        assert!(disabled_results[0]
            .snippet
            .contains("member-signature menu; read a member for its body"));
        assert!(!disabled_results[0].snippet.contains("aft_zoom"));
    }

    #[test]
    fn oversized_rank0_full_expansion_renders_budgeted_head_slice() {
        // Use a 300-line symbol so the top result is truncated to a head slice,
        // setting incomplete=true instead of using the small default preview.
        let dir = tempfile::tempdir().expect("tempdir");
        let mut results = vec![write_symbol_hit(dir.path(), "huge.rs", "huge", 300)];
        results[0].semantic_score = Some(0.99);
        results[0].score = 0.99;

        let incomplete = enrich_snippets_from_source(&mut results, dir.path());

        assert!(incomplete);
        assert!(results[0].snippet.contains("line249"));
        assert!(!results[0].snippet.contains("line299"));
        assert!(results[0]
            .snippet
            .contains("… +50 more lines — zoom huge for the full body"));
        assert!(
            !results[0].snippet.contains(RANK0_FULL_SYMBOL_NOTICE),
            "capped fallback is incomplete — must NOT claim no-re-read"
        );
    }

    #[test]
    fn rank0_expansion_includes_leading_doc_and_excludes_trailing_neighbor() {
        // A symbol preceded by a doc comment and a decorator, with a NEXT symbol
        // immediately after. Rank-0 expansion must show the doc + the symbol, and
        // must NOT bleed the following symbol in.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("doc.ts");
        let content = "import x from 'y';\n\
                       \n\
                       /** Does the thing. */\n\
                       @decorator\n\
                       export function target() {\n\
                       \x20\x20return 1;\n\
                       }\n\
                       \n\
                       export function nextSymbol() {\n\
                       \x20\x20return 2;\n\
                       }\n";
        std::fs::write(&path, content).expect("write");
        // target() body spans the `export function target` line (index 4) through
        // its closing brace (index 6), 0-based inclusive.
        let mut results = vec![HybridResult {
            file: path,
            name: "target".to_string(),
            kind: SymbolKind::Function,
            start_line: 4,
            end_line: 6,
            exported: true,
            snippet: String::new(),
            score: 0.99,
            source: "semantic",
            semantic_score: Some(0.99),
            lexical_score: None,
            hybrid_boosted: false,
            exact: false,
            textual_evidence: false,
            fusion_score: 0.0,
        }];

        enrich_snippets_from_source(&mut results, dir.path());
        let snippet = &results[0].snippet;

        assert!(
            snippet.contains("Does the thing."),
            "leading doc comment must be included: {snippet}"
        );
        assert!(
            snippet.contains("@decorator"),
            "leading decorator must be included: {snippet}"
        );
        assert!(
            snippet.contains("export function target()"),
            "symbol signature must be present: {snippet}"
        );
        assert!(
            !snippet.contains("nextSymbol"),
            "trailing neighbor must NOT bleed in: {snippet}"
        );
        assert!(
            snippet.contains(RANK0_FULL_SYMBOL_NOTICE),
            "full expansion must carry the no-re-read notice: {snippet}"
        );
    }

    #[test]
    fn rank0_expansion_does_not_include_c_preprocessor_lines() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("target.c");
        let content = "#include <x.h>
                       int target(void) {
                         return 0;
                       }
";
        std::fs::write(&path, content).expect("write");
        let mut results = vec![HybridResult {
            file: path,
            name: "target".to_string(),
            kind: SymbolKind::Function,
            start_line: 1,
            end_line: 3,
            exported: false,
            snippet: String::new(),
            score: HIGH_CONFIDENCE_COSINE_FLOOR,
            source: "semantic",
            semantic_score: Some(HIGH_CONFIDENCE_COSINE_FLOOR),
            lexical_score: None,
            hybrid_boosted: false,
            exact: false,
            textual_evidence: false,
            fusion_score: 0.0,
        }];

        enrich_snippets_from_source(&mut results, dir.path());
        let snippet = &results[0].snippet;

        assert!(
            snippet.contains("int target(void)"),
            "symbol signature must be present: {snippet}"
        );
        assert!(
            !snippet.contains("#include <x.h>"),
            "C preprocessor directives must not be treated as symbol docs: {snippet}"
        );
        assert!(
            snippet.contains(RANK0_FULL_SYMBOL_NOTICE),
            "full expansion must carry the no-re-read notice: {snippet}"
        );
    }

    #[test]
    fn weak_top_match_emits_low_confidence_note() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut hit = write_symbol_hit(dir.path(), "a.rs", "foo", 2);
        // Top semantic cosine below the weak floor.
        hit.semantic_score = Some(0.22);
        hit.score = 0.22;
        let results = vec![hit];
        let text = format_semantic_text(&results, dir.path(), false, false, None);
        assert!(
            text.contains("Top match is weak"),
            "expected weak-match note, got: {text}"
        );
    }

    #[test]
    fn strong_top_match_has_no_low_confidence_note() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut hit = write_symbol_hit(dir.path(), "a.rs", "foo", 2);
        hit.semantic_score = Some(0.72);
        hit.score = 0.72;
        let results = vec![hit];
        let text = format_semantic_text(&results, dir.path(), false, false, None);
        assert!(!text.contains("Top match is weak"), "got: {text}");
        // And no unconditional "[index: ready]" tax on the happy path.
        assert!(!text.contains("[index: ready]"), "got: {text}");
    }

    #[test]
    fn no_zoom_hint_when_all_snippets_fit() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Two small symbols (3 lines each), both within their rank budget.
        let mut results = vec![
            write_symbol_hit(dir.path(), "a.rs", "foo", 3),
            write_symbol_hit(dir.path(), "b.rs", "bar", 3),
        ];
        let incomplete = enrich_snippets_from_source(&mut results, dir.path());
        assert!(!incomplete);
        let text = format_semantic_text(&results, dir.path(), false, incomplete, None);
        assert!(!text.contains("+"), "no truncation marker expected: {text}");
        assert!(!text.contains("aft_zoom"), "no zoom hint expected: {text}");
    }

    #[test]
    fn enrich_handles_missing_file_gracefully() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut results = vec![HybridResult {
            file: dir.path().join("does-not-exist.rs"),
            name: "ghost".to_string(),
            kind: SymbolKind::Function,
            start_line: 0,
            end_line: 9,
            exported: false,
            snippet: String::new(),
            score: 0.5,
            source: "semantic",
            semantic_score: Some(0.5),
            lexical_score: None,
            hybrid_boosted: false,
            exact: false,
            textual_evidence: false,
            fusion_score: 0.0,
        }];
        // Must not panic; header renders, no snippet body.
        let _ = enrich_snippets_from_source(&mut results, dir.path());
        assert!(results[0].snippet.is_empty());
        let text = format_result_sections(&results, dir.path());
        assert!(text.contains("ghost [function]"));
    }

    #[test]
    fn groups_render_in_rank_order_not_alphabetical() {
        let dir = tempfile::tempdir().expect("tempdir");
        // zzz.rs holds the top hit, aaa.rs the second. Alphabetical grouping
        // (the old BTreeMap bug) would put aaa.rs first; rank order keeps zzz.
        let results = vec![
            write_symbol_hit(dir.path(), "zzz.rs", "top", 1),
            write_symbol_hit(dir.path(), "aaa.rs", "second", 1),
        ];
        let text = format_result_sections(&results, dir.path());
        let zzz_at = text.find("zzz.rs").expect("zzz present");
        let aaa_at = text.find("aaa.rs").expect("aaa present");
        assert!(zzz_at < aaa_at, "top-ranked file must render first: {text}");
    }

    #[test]
    fn absent_warm_callgraph_emits_no_blast_radius() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = test_context(dir.path());
        let results = vec![write_symbol_hit(dir.path(), "target.rs", "target", 1)];

        let text = format_semantic_text(&results, dir.path(), false, false, Some(&ctx));

        assert!(
            !text.contains("↩"),
            "cold store should not annotate rows: {text}"
        );
    }

    /// A symbol hit is annotated with its caller count and the callers' files
    /// from the index store's current call graph.
    #[test]
    fn symbol_hit_is_annotated_with_callers_from_the_index_store() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        std::fs::create_dir_all(&root).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        std::fs::write(root.join("lib.rs"), "pub fn target() {}\n").unwrap();
        std::fs::write(root.join("first.rs"), "fn a() { crate::target(); }\n").unwrap();
        std::fs::write(root.join("second.rs"), "fn b() { crate::target(); }\n").unwrap();
        std::fs::write(
            root.join("main.rs"),
            "mod first;\nmod second;\nmod lib;\nuse lib::target;\nfn c() { target(); }\n",
        )
        .unwrap();
        let checkout = crate::data_layer::runtime::DataCheckout::open_planes(
            &root,
            &temp.path().join("store"),
            None,
            crate::data_layer::checkout::Planes {
                text: false,
                callgraph: true,
            },
        )
        .unwrap();
        let crate::data_layer::runtime::Fresh::Ready(view) =
            checkout.fresh_view(Duration::from_secs(60))
        else {
            panic!("call graph did not publish");
        };
        let callers = crate::commands::callgraph_store_adapter::callers_result(
            &view.callgraph(),
            Path::new("lib.rs"),
            "target",
            1,
            true,
        )
        .expect("callers of target");
        assert!(callers.total_callers >= 1, "fixture has callers");
        for name in ["target", "a"] {
            let path = Path::new(if name == "a" { "first.rs" } else { "lib.rs" });
            let full = crate::commands::callgraph_store_adapter::callers_result(
                &view.callgraph(),
                path,
                name,
                1,
                true,
            )
            .unwrap();
            let known = known_callers(&view.callgraph(), path, name, 1, true).unwrap();
            assert_eq!(known.total_callers, full.total_callers, "{name}");
            assert_eq!(
                serde_json::to_value(&known.callers).unwrap(),
                serde_json::to_value(&full.callers).unwrap(),
                "{name}"
            );
        }

        let mut hit = snippet_hit(
            root.join("lib.rs"),
            "target",
            SymbolKind::Function,
            0,
            0,
            0.5,
        );
        hit.source = "semantic";
        let annotation = blast_radius_annotation_for_result(&view.callgraph(), &view, &hit)
            .expect("a symbol hit with callers is annotated");
        assert!(
            annotation.starts_with(&format!("  ↩{}", callers.total_callers)),
            "{annotation}"
        );

        // A lexical row, or a file the call graph doesn't cover, gets none.
        hit.source = "lexical";
        assert!(blast_radius_annotation_for_result(&view.callgraph(), &view, &hit).is_none());
        let mut outside = snippet_hit(
            temp.path().join("elsewhere.rs"),
            "target",
            SymbolKind::Function,
            0,
            0,
            0.5,
        );
        outside.source = "semantic";
        assert!(blast_radius_annotation_for_result(&view.callgraph(), &view, &outside).is_none());
    }

    /// Until a root's symbols are all loaded, search does not rank by the
    /// few tables that single outlines left in the cache.
    #[test]
    fn a_symbol_cache_that_is_still_to_be_filled_is_not_ready() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::write(root.join("one.rs"), "pub fn one() {}\n").unwrap();
        std::fs::write(root.join("two.rs"), "pub fn two() {}\n").unwrap();
        let ctx = test_context(&root);
        ctx.set_canonical_cache_root(root.clone());
        ctx.set_worker_only_routes(true);
        crate::data_layer::outline::root_bound(&ctx, ctx.subc_lifecycle_admission());
        let extensions = crate::commands::semantic_search::planner::install_defaults();
        let source = RuntimeReadinessSource { ctx: &ctx };
        let ready = || {
            extensions
                .sample_readiness(&extensions::Root::new(
                    &root,
                    &source as &dyn extensions::ReadinessSource,
                ))
                .symbol_index
        };
        ctx.provider().list_symbols(&root.join("one.rs")).unwrap();
        assert_eq!(ctx.symbol_cache().read().unwrap().len(), 1);
        assert!(!ready(), "one outlined file passed for the whole root");

        ctx.note_tool_call();
        let deadline = Instant::now() + Duration::from_secs(60);
        while !ready() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(ctx.symbol_cache().read().unwrap().len(), 2);
    }

    /// After a restart a worker checkout's waiting changes are resolved by
    /// its first call-graph call. A search before that starts no refresh and
    /// shows no caller count, which could be out of date.
    #[test]
    fn a_search_in_an_unused_worker_checkout_shows_no_callers_and_starts_no_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let text = "pub mod callers;\npub fn target() {}\n";
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::write(root.join("src/lib.rs"), text).unwrap();
        let callers = root.join("src/callers.rs");
        std::fs::write(&callers, "fn a() { crate::target(); }\n").unwrap();
        let mut hit = snippet_hit(
            root.join("src/lib.rs"),
            "target",
            SymbolKind::Function,
            1,
            1,
            0.5,
        );
        hit.source = "semantic";
        let results = vec![hit];
        let ctx = test_context(&root);
        let outcome = crate::data_layer::surfaces::index_root(
            &root,
            &ctx.storage_dir(),
            crate::data_layer::checkout::Planes::ALL,
        )
        .unwrap();
        assert!(outcome.published);
        let text = "fn a() { crate::target(); }\nfn b() { crate::target(); }\n";
        std::fs::write(&callers, text).unwrap();

        ctx.set_canonical_cache_root(root.clone());
        ctx.set_worker_only_routes(true);
        crate::data_layer::runtime::root_bound(&ctx);
        let checkout = ctx.data_checkout().expect("the checkout binds");
        let search = || format_semantic_text(&results, &root, false, false, Some(&ctx));
        let text = search();
        std::thread::sleep(Duration::from_millis(300));
        assert!(!text.contains('↩') && !search().contains('↩'), "{text}");
        assert_eq!(checkout.checkout().status().callgraph_pending, 1);

        assert!(matches!(
            checkout.fresh_view(Duration::from_secs(60)),
            crate::data_layer::runtime::Fresh::Ready(_)
        ));
        let text = search();
        assert!(text.contains("↩2"), "{text}");
    }

    #[test]
    fn more_available_appends_raise_topk_note() {
        let dir = tempfile::tempdir().expect("tempdir");
        let results = vec![write_symbol_hit(dir.path(), "a.rs", "foo", 1)];
        let text = format_semantic_text(&results, dir.path(), true, false, None);
        assert!(text.contains("More results available; raise topK to see more."));
    }

    #[test]
    fn file_summary_json_uses_summary_location_instead_of_line_numbers() {
        let result = HybridResult {
            file: PathBuf::from("/project/src/index.ts"),
            name: "index".to_string(),
            kind: SymbolKind::FileSummary,
            start_line: 0,
            end_line: 0,
            exported: false,
            snippet: String::new(),
            score: 0.75,
            source: "semantic",
            semantic_score: Some(0.75),
            lexical_score: None,
            hybrid_boosted: false,
            exact: false,
            textual_evidence: false,
            fusion_score: 0.0,
        };

        let json = result_to_json(&result);

        assert_eq!(json["kind"], "file_summary");
        assert_eq!(json["location"], "[file summary]");
        assert!(json["start_line"].is_null());
        assert!(json["end_line"].is_null());
        assert_eq!(json["source"], "semantic");
        assert_eq!(json["semantic_score"], 0.75);
        assert!(json["lexical_score"].is_null());
    }

    #[test]
    fn fallback_walk_stopped_by_deadline_reports_walk() {
        let project = tempfile::tempdir().expect("create project dir");
        std::fs::create_dir_all(project.path().join("src")).expect("create source dir");
        std::fs::write(project.path().join("src/lib.rs"), "pub fn marker() {}\n")
            .expect("write source file");
        let expired = Instant::now()
            .checked_sub(DEGRADED_GREP_WALK_BUDGET + Duration::from_secs(1))
            .expect("expired walk deadline");

        let (files, file_cap_reached, walk_budget_reached, _) =
            collect_degraded_grep_files(project.path(), false, expired);
        assert!(files.is_empty(), "the expired walk must stop before a file");
        assert!(!file_cap_reached);
        assert!(
            walk_budget_reached,
            "the fallback walk stopped at its time bound"
        );

        let envelope = fallback_search_envelope(0, true, false, walk_budget_reached)
            .expect("a stopped fallback walk has an envelope");
        assert_eq!(envelope.reason, Some(crate::list_envelope::Reason::Walk));
        assert_eq!(
            crate::list_envelope::render_trailer(&envelope).as_deref(),
            Some("shown 0 of ≥1 results (walk) · narrow: offset, topK, path, includeTests")
        );

        let page_cut = fallback_search_envelope(3, true, false, false)
            .expect("a complete fallback page with more results has an envelope");
        assert_eq!(page_cut.reason, Some(crate::list_envelope::Reason::Cap));
        assert_eq!(
            crate::list_envelope::render_trailer(&page_cut).as_deref(),
            Some("shown 3 of ≥4 results (cap) · narrow: offset, topK, path, includeTests")
        );
    }
}

#[cfg(test)]
#[test]
fn lexical_missing_tokens_skip_window_scans() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("source.rs");
    fs::write(&file, "common unrelated\n".repeat(1000)).unwrap();
    for tokens in [vec!["common".to_string(), "rare".to_string()], vec![]] {
        crate::search_hot_path_measurements::reset();
        assert_eq!(
            lexical_candidate_exactness(&file, "common rare", &tokens),
            (false, 0, None)
        );
        assert_eq!(
            crate::search_hot_path_measurements::counts().token_scans
                + crate::search_hot_path_measurements::counts().token_lines_scanned,
            0
        );
    }
}

#[cfg(test)]
#[test]
fn lexical_single_token_and_empty_token_phrase_evidence_are_preserved() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("source.rs");
    fs::write(&file, "common unrelated\n").unwrap();
    assert_eq!(
        lexical_candidate_exactness(&file, "where common", &["common".to_string()]),
        (true, 0, Some(1))
    );
    assert_eq!(
        lexical_candidate_exactness(&file, "common unrelated", &[]),
        (true, 1, Some(1))
    );
}

/// Requests that carry `pattern`: validation, the pattern-alone route, and the
/// split plan served end to end.
#[cfg(test)]
mod split_request_tests {
    use super::*;
    use crate::config::Config;
    use crate::parser::TreeSitterProvider;

    fn context(root: &Path) -> AppContext {
        let ctx = crate::test_context(
            Box::new(TreeSitterProvider::new()),
            Config {
                project_root: Some(root.to_path_buf()),
                ..Config::default()
            },
        );
        *ctx.semantic_index_status()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = SemanticIndexStatus::Disabled;
        aft_engine::test_bridge::display_data::surfaces::serve_text_index_for_test(&ctx);
        ctx
    }

    fn request(params: serde_json::Value) -> RawRequest {
        let mut object = serde_json::json!({
            "id": "split-request-test",
            "command": "semantic_search",
        });
        for (key, value) in params.as_object().expect("params object") {
            object[key] = value.clone();
        }
        serde_json::from_value(object).expect("request")
    }

    fn search(ctx: &AppContext, params: serde_json::Value) -> serde_json::Value {
        crate::tools_test_support::with_generous_scan_budgets(|| {
            serde_json::to_value(handle_semantic_search(&request(params), ctx)).expect("response")
        })
    }

    fn file_names(response: &serde_json::Value) -> Vec<String> {
        response["results"]
            .as_array()
            .expect("results")
            .iter()
            .map(|result| {
                let file = result["file"].as_str().expect("file").replace('\\', "/");
                file.rsplit('/').next().unwrap_or_default().to_string()
            })
            .collect()
    }

    #[test]
    fn split_header_definitions_take_first_page_slots_before_paging() {
        let project = tempfile::tempdir().expect("project");
        let root = std::fs::canonicalize(project.path()).expect("canonical root");
        let query = "scheduler drains the work queue";
        for i in 0..12 {
            std::fs::write(root.join(format!("builder{i:02}.md")), query).expect("query fixture");
        }
        for file in ["loader.rs", "secondary.rs"] {
            std::fs::write(root.join(file), "pub fn load_config() {}\n").expect("definition");
        }
        let ctx = context(&root);
        let query_order = file_names(&search(
            &ctx,
            serde_json::json!({"query": query, "topK": 20}),
        ));
        assert_eq!(query_order.len(), 12, "{query_order:?}");

        let page1 = search(
            &ctx,
            serde_json::json!({"query": query, "pattern": "load_config"}),
        );
        let text = page1["text"].as_str().expect("text");
        let header = text.lines().next().expect("pattern header");
        assert!(header.contains("loader.rs:1, secondary.rs:1"), "{text}");
        let mut expected = query_order;
        expected.splice(3..3, ["loader.rs".to_string(), "secondary.rs".to_string()]);
        assert_eq!(file_names(&page1), expected[..10], "{text}");

        let narrow = search(
            &ctx,
            serde_json::json!({"query": query, "pattern": "load_config", "topK": 3}),
        );
        assert_eq!(file_names(&narrow), expected[..3]);
        assert_eq!(
            narrow["text"].as_str().unwrap().lines().next(),
            Some(header)
        );

        let page2 = search(
            &ctx,
            serde_json::json!({"query": query, "pattern": "load_config", "offset": 10}),
        );
        assert_eq!(file_names(&page2), expected[10..], "{page2}");
    }

    #[test]
    fn split_header_keeps_regex_count_and_definition_without_query_overlap() {
        let (_dir, root) = project();
        let ctx = context(&root);
        let response = search(
            &ctx,
            serde_json::json!({ "query": "scheduler drains the work queue", "pattern": "load_config" }),
        );
        let text = response["text"].as_str().expect("text");
        let site = Path::new("src").join("loader.rs");
        assert_eq!(
            text.lines().next().expect("pattern header"),
            format!(
                "[pattern `load_config`: 3 files matched the regex; defined in {}:1]",
                site.display()
            ),
        );
    }

    #[test]
    fn split_header_definitions_can_fill_an_empty_query_page() {
        let project = tempfile::tempdir().expect("project");
        let root = std::fs::canonicalize(project.path()).expect("canonical root");
        for file in ["loader.rs", "secondary.rs"] {
            std::fs::write(root.join(file), "pub fn load_config() {}\n").expect("definition");
        }
        let ctx = context(&root);
        let reply = search(
            &ctx,
            serde_json::json!({"query": "quartz hexagonal beacons", "pattern": "load_config"}),
        );
        assert_eq!(reply["success"], true, "{reply}");
        assert_eq!(file_names(&reply), ["loader.rs", "secondary.rs"]);
    }

    #[test]
    fn qualified_content_precedes_part_declarations_and_keeps_fallback() {
        let project = tempfile::tempdir().expect("project");
        let root = std::fs::canonicalize(project.path()).expect("canonical root");
        for (file, source) in [
            ("bare.rs", "pub fn step() {}\npub fn perform_action() {}"),
            ("painted.rs", "fn draw() { let _ = MotionIntent::STEP; }"),
            ("window.rs", "fn nearby() { let _ = (MotionIntent, STEP); }"),
            ("dotted.rs", "fn act() { canvas.perform_action(); }"),
        ] {
            std::fs::write(root.join(file), source).expect("source fixture");
        }
        let ctx = context(&root);
        for (query, expected) in [
            (
                "MotionIntent::STEP",
                &["painted.rs", "bare.rs", "window.rs"][..],
            ),
            ("canvas.perform_action", &["dotted.rs", "bare.rs"][..]),
        ] {
            let first = search(&ctx, serde_json::json!({"query": query, "topK": 1}));
            assert_eq!(file_names(&first), expected[..1], "{query}: {first}");
            let rest = search(
                &ctx,
                serde_json::json!({"query": query, "topK": 2, "offset": 1}),
            );
            assert_eq!(file_names(&rest), expected[1..], "{query}: {rest}");
        }
    }

    #[test]
    fn qualified_content_keeps_declaration_evidence_in_a_literal_holding_file() {
        let project = tempfile::tempdir().expect("project");
        let root = std::fs::canonicalize(project.path()).expect("canonical root");
        for (file, source) in [
            ("bare.rs", "pub fn step() {}"),
            ("uses.rs", "fn draw() { let _ = MotionIntent::STEP; }"),
            (
                "with_literal.rs",
                "pub fn step() { let _ = MotionIntent::STEP; }",
            ),
        ] {
            std::fs::write(root.join(file), source).expect("source fixture");
        }
        let ctx = context(&root);
        let reply = search(&ctx, serde_json::json!({"query": "MotionIntent::STEP"}));
        assert_eq!(
            file_names(&reply)[..3],
            ["with_literal.rs", "uses.rs", "bare.rs"]
        );
        assert_eq!(
            reply["structuredContent"]["results"][0]["evidence_descriptor"]["kind"],
            "definition"
        );
    }

    #[test]
    fn qualified_shape_requires_a_whole_unquoted_chain_of_identifiers() {
        for name in ["A::B", "a.b", " A::b::C ", "A.b::STEP", "_a.a_2"] {
            assert!(exact_lane::is_qualified_name(name), "{name}");
        }
        for other in [
            "A", "a/b.c", "a::2b", ".x", "a::", "a..b", "'a.b'", "find a.b", "a:b",
        ] {
            assert!(!exact_lane::is_qualified_name(other), "{other}");
        }
    }

    /// A project where `load` is defined once, used in a few source files and
    /// described in prose files that never name it.
    fn project() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("project");
        let root = std::fs::canonicalize(dir.path()).expect("canonical root");
        let write = |name: &str, content: &str| {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
            std::fs::write(path, content).expect("write fixture");
        };
        write(
            "src/loader.rs",
            "pub fn load_config() -> Config {\n    Config::default()\n}\n",
        );
        write(
            "src/main.rs",
            "fn main() {\n    let config = load_config();\n}\n",
        );
        write("src/cli.rs", "fn run() {\n    load_config();\n}\n");
        write(
            "src/scheduler.rs",
            "// The scheduler drains the work queue in priority order.\nfn drain_queue() {}\n",
        );
        write(
            "docs/queue.md",
            "# Queue\n\nThe scheduler drains the work queue in priority order.\n",
        );
        (dir, root)
    }

    /// An uncompilable pattern is refused with grep's `invalid_pattern` code and
    /// grep's error text, whether or not `query` is also given. Benchmark
    /// harnesses send an invalid escape and rely on this code to detect that
    /// the engine supports `pattern`.
    #[test]
    fn invalid_pattern_is_refused_with_the_invalid_pattern_code() {
        let (_dir, root) = project();
        let ctx = context(&root);
        for params in [
            serde_json::json!({ "pattern": r"\q" }),
            serde_json::json!({ "query": "how is config loaded", "pattern": r"\q" }),
        ] {
            let response = search(&ctx, params);
            assert_eq!(response["success"], false, "{response}");
            assert_eq!(response["code"], "invalid_pattern", "{response}");
            let message = response["message"].as_str().expect("message");
            assert!(
                message.contains("regex parse error") && message.contains('^'),
                "grep's text with the error position: {message}"
            );
        }
    }

    /// A pattern preview names its symbol from the symbol cache while the
    /// entry describes the file, parses otherwise, and never fills the cache:
    /// how full it is decides which ranking a later search uses.
    #[test]
    fn pattern_previews_read_the_symbol_cache_and_never_fill_it() {
        let (_dir, root) = project();
        let ctx = context(&root);
        let loader = root.join("src").join("loader.rs");
        let shape = || ctx.symbol_cache().read().unwrap().memory_shape();
        let preview = || {
            let reply = search(
                &ctx,
                serde_json::json!({"query": "scheduler drains the work queue", "pattern": "load_config"}),
            );
            let row = file_names(&reply)
                .iter()
                .position(|name| name == "loader.rs")
                .unwrap_or_else(|| panic!("the definition is shown: {reply}"));
            reply["results"][row]["name"].clone()
        };

        let empty = shape();
        assert_eq!(preview(), "load_config");
        assert_eq!(shape(), empty, "a parsed preview is not kept");

        // A renamed symbol under the file's real content shows which source
        // the preview came from.
        let source = std::fs::read_to_string(&loader).unwrap();
        let mut symbols = crate::parser::FileParser::new()
            .extract_symbols(&loader)
            .unwrap();
        symbols[0].name = "from_the_cache".to_string();
        ctx.symbol_cache().write().unwrap().insert(
            loader.clone(),
            std::time::SystemTime::UNIX_EPOCH,
            source.len() as u64,
            crate::parser::content_hash_for_source(&source),
            symbols,
        );
        let filled = shape();
        assert_eq!(preview(), "from_the_cache");
        assert_eq!(shape(), filled, "a cached preview leaves the cache alone");

        std::fs::write(&loader, format!("// moved\n{source}")).unwrap();
        assert_eq!(preview(), "load_config", "an edited file is parsed");
        assert_eq!(shape(), filled);
    }

    fn git_init(root: &Path) {
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .status()
            .expect("git init")
            .success());
    }

    fn external_context(session: &Path, storage: &Path, restricted: bool) -> AppContext {
        crate::test_context(
            Box::new(TreeSitterProvider::new()),
            Config {
                project_root: Some(session.to_path_buf()),
                storage_dir: Some(storage.to_path_buf()),
                file_access: aft_base::config::FileAccessConfig {
                    outside_project: if restricted {
                        aft_base::config::OutsideProject::Refuse
                    } else {
                        aft_base::config::OutsideProject::Ask
                    },
                },
                ..Config::default()
            },
        )
    }

    fn seed_ignored_legacy_cache(root: &Path, storage: &Path) {
        let cache = crate::search_index::resolve_cache_dir(root, Some(storage));
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("cache.bin"), b"obsolete search cache").unwrap();
    }

    fn assert_external_split(response: &serde_json::Value, root: &Path) {
        assert_eq!(response["success"], true, "{response}");
        assert_eq!(response["interpreted_as"], "split", "{response}");
        assert_eq!(response["external_root"], root.display().to_string());
        assert_eq!(response["pattern_summary"]["files_matched"], 3);
        assert!(
            file_names(response).contains(&"loader.rs".to_string()),
            "{response}"
        );
        assert!(
            file_names(response).contains(&"scheduler.rs".to_string()),
            "{response}"
        );
        assert!(
            response["text"]
                .as_str()
                .unwrap()
                .starts_with("[pattern `load_config`: 3 files matched the regex"),
            "{response}"
        );
        for result in response["results"].as_array().unwrap() {
            assert!(
                Path::new(result["file"].as_str().unwrap()).starts_with(root),
                "{result}"
            );
        }
    }

    /// A prose search of another project nobody has open would have used
    /// semantic results; the reply says once per session that semantic search
    /// is off for it and how the user can turn it on, then stays quiet.
    #[test]
    fn search_of_a_project_nobody_opened_says_semantic_is_off_once_per_session() {
        let session = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let (_dir, root) = project();
        git_init(&root);
        let ctx = external_context(session.path(), storage.path(), false);
        let query = "scheduler drains the work queue";
        let notice_prefix = "This repository is not open for meaning search.";
        let ask = |session_id: &str| {
            search(
                &ctx,
                serde_json::json!({"query": query, "path": root, "session_id": session_id}),
            )
        };

        let first = ask("ses_notice_first");
        assert_eq!(first["success"], true, "{first}");
        let text = first["text"].as_str().unwrap();
        let notices = text
            .lines()
            .filter(|line| line.starts_with(notice_prefix))
            .collect::<Vec<_>>();
        assert_eq!(notices.len(), 1, "{text}");
        assert_eq!(
            notices[0],
            "This repository is not open for meaning search. Use exact search, or ask the person to include the repository in indexing."
        );

        let second = ask("ses_notice_first");
        assert_eq!(second["success"], true, "{second}");
        assert!(
            !second["text"].as_str().unwrap().contains(notice_prefix),
            "the same session is told only once: {second}"
        );
        assert!(second.get("semantic_notice").is_none(), "{second}");

        // Once a session has the project open, nobody is told it is off.
        crate::semantic_admission::note_opened("ses_notice_opener", &root);
        let opened = ask("ses_notice_other");
        crate::semantic_admission::note_closed("ses_notice_opener", &root);
        assert!(
            !opened["text"].as_str().unwrap().contains(notice_prefix),
            "{opened}"
        );
    }

    #[test]
    fn external_pattern_split_unindexed() {
        let session = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let (_dir, root) = project();
        git_init(&root);
        let ctx = external_context(session.path(), storage.path(), false);
        let params = serde_json::json!({
            "query": "scheduler drains the work queue", "pattern": "load_config", "path": root,
        });
        let no_read_budget = external_disk_check::Budgets {
            reread: Duration::ZERO,
            ..external_disk_check::GENEROUS_BUDGETS
        };
        let bounded = external_disk_check::with_budgets_for_test(no_read_budget, || {
            serde_json::to_value(handle_semantic_search(&request(params.clone()), &ctx))
                .expect("response")
        });
        assert_eq!(bounded["success"], true, "{bounded}");
        assert_eq!(
            bounded["unindexed_scan"]["pattern_complete"], false,
            "{bounded}"
        );
        assert!(
            bounded.get("pattern_coverage_complete").is_none(),
            "{bounded}"
        );
        let summary = &bounded["pattern_summary"];
        assert_eq!(summary["examination_capped"], true, "{bounded}");
        assert_eq!(summary["candidate_files"], 5, "{bounded}");
        assert_eq!(summary["files_examined"], 0, "{bounded}");
        assert_eq!(summary["files_matched"], 0, "{bounded}");
        let text = bounded["text"].as_str().unwrap();
        assert!(
            text.contains(
                "The bounded lexical scan reached 5 files on disk and resolved 0 before its time limit (5 not read; walk complete: true); the query was ranked over 0 of them before its time limit."
            ),
            "{text}"
        );
        assert!(
            text.contains("The pattern examination was bounded"),
            "{text}"
        );

        let response =
            crate::tools_test_support::with_generous_scan_budgets(|| search(&ctx, params.clone()));
        assert_external_split(&response, &root);
        assert_eq!(
            response["pattern_summary"]["examination_capped"], false,
            "{response}"
        );
        // Without an index every file is a candidate, not only the three
        // whose text could hold the pattern.
        assert_eq!(
            response["pattern_summary"]["files_examined"], 5,
            "{response}"
        );
        assert_eq!(response["unindexed_scan"]["reread"], 5, "{response}");
        let text = response["text"].as_str().unwrap();
        assert!(text.contains("No AFT index"), "{text}");
        assert!(
            text.contains(
                "The bounded lexical scan checked all 5 files on disk; the pattern and query were searched over the text files admitted by that scan."
            ),
            "{text}"
        );
        assert!(response.get("saved_index_check").is_none(), "{response}");

        // Too little time to index every file: the pattern is still complete,
        // and only the query is reported as partly ranked.
        std::fs::write(
            root.join("src/loader_test.rs"),
            "fn t() { load_config(); }\n",
        )
        .unwrap();
        external_disk_check::WORK_LIMIT_FOR_TEST.with(|limit| limit.set(Some(2)));
        let partly_ranked = search(&ctx, params);
        external_disk_check::WORK_LIMIT_FOR_TEST.with(|limit| limit.set(None));
        assert_eq!(
            partly_ranked["pattern_summary"]["files_matched"], 3,
            "{partly_ranked}"
        );
        assert_eq!(partly_ranked["complete"], false, "{partly_ranked}");
        assert_eq!(
            partly_ranked["pattern_coverage_complete"], true,
            "{partly_ranked}"
        );
        assert_eq!(
            partly_ranked["unindexed_scan"]["query_files_ranked"], 2,
            "{partly_ranked}"
        );
        let text = partly_ranked["text"].as_str().unwrap();
        assert!(
            text.contains(
                "The bounded lexical scan checked the pattern in all 5 non-test files on disk; the query was ranked over 2 of them."
            ),
            "{text}"
        );
        assert!(
            !text.contains("The pattern examination was bounded"),
            "{text}"
        );
    }

    #[test]
    fn external_pattern_alone_and_zero_matches() {
        for indexed in [false, true] {
            let session = tempfile::tempdir().unwrap();
            let storage = tempfile::tempdir().unwrap();
            let (_dir, root) = project();
            git_init(&root);
            if indexed {
                seed_ignored_legacy_cache(&root, storage.path());
            }
            let ctx = external_context(session.path(), storage.path(), false);
            let response = search(
                &ctx,
                serde_json::json!({"pattern": "load_config", "path": root}),
            );
            assert_eq!(response["success"], true, "{response}");
            assert_eq!(response["interpreted_as"], "regex");
            assert_eq!(response["query"], "");
            let names = file_names(&response);
            assert_eq!(names.first().unwrap(), "loader.rs", "{response}");
            assert_eq!(names.len(), 3, "{response}");
            for query in [None, Some("scheduler drains the work queue")] {
                let response = search(
                    &ctx,
                    serde_json::json!({
                        "query": query, "pattern": "no_such_identifier_x", "path": root,
                    }),
                );
                assert_eq!(response["success"], true, "{response}");
                assert!(
                    response.get("zero_result_escalation").is_none(),
                    "{response}"
                );
                let text = response["text"].as_str().unwrap();
                assert!(text.contains("no match]"), "{text}");
                if query.is_none() {
                    assert!(file_names(&response).is_empty());
                } else {
                    assert_eq!(response["pattern_summary"]["files_matched"], 0);
                }
            }
        }
    }

    #[test]
    fn external_pattern_restrictions_refuse_before_loading() {
        let session = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let (_dir, root) = project();
        git_init(&root);
        for configured in [false, true] {
            let ctx = external_context(session.path(), storage.path(), configured);
            let _guard = (!configured).then(|| ctx.force_restrict_guard("split-request-test"));
            for query in [None, Some("scheduler drains the work queue")] {
                let response = search(
                    &ctx,
                    serde_json::json!({
                        "query": query, "pattern": "load_config", "path": root,
                    }),
                );
                assert_eq!(response["code"], "path_outside_root", "{response}");
                assert!(response["message"]
                    .as_str()
                    .unwrap()
                    .contains("path restriction is enabled"));
            }
        }
    }

    #[test]
    fn external_pattern_current_project_path_is_unchanged() {
        let (_dir, root) = project();
        git_init(&root);
        let ctx = context(&root);
        for query in [None, Some("scheduler drains the work queue")] {
            let without = search(
                &ctx,
                serde_json::json!({"query": query, "pattern": "load_config"}),
            );
            let with = search(
                &ctx,
                serde_json::json!({"query": query, "pattern": "load_config", "path": root}),
            );
            assert_eq!(with, without);
        }
    }

    #[test]
    fn a_request_without_query_or_pattern_is_refused() {
        let (_dir, root) = project();
        let ctx = context(&root);
        for params in [
            serde_json::json!({}),
            serde_json::json!({ "pattern": "   " }),
            serde_json::json!({ "query": "  ", "pattern": "" }),
        ] {
            let response = search(&ctx, params.clone());
            assert_eq!(response["success"], false, "{params}: {response}");
            assert_eq!(response["code"], "invalid_request", "{params}: {response}");
        }
        let response = search(&ctx, serde_json::json!({ "query": "x", "pattern": 7 }));
        assert_eq!(response["code"], "invalid_request", "{response}");
    }

    /// An empty or whitespace pattern is absent: the reply is the query-only
    /// reply, byte for byte.
    #[test]
    fn a_blank_pattern_leaves_the_query_only_reply_unchanged() {
        let (_dir, root) = project();
        let ctx = context(&root);
        let query_only = search(
            &ctx,
            serde_json::json!({ "query": "scheduler drains queue" }),
        );
        for blank in ["", "  \t"] {
            let with_blank = search(
                &ctx,
                serde_json::json!({ "query": "scheduler drains queue", "pattern": blank }),
            );
            assert_eq!(with_blank, query_only);
        }
    }

    #[test]
    fn external_unindexed_scan_cap_counts_unranked_results() {
        let session = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let root = external.path();
        git_init(root);
        std::fs::write(root.join("notes.txt"), "load config sentinel\n".repeat(2)).unwrap();
        let ctx = external_context(session.path(), storage.path(), false);
        let response = search(
            &ctx,
            serde_json::json!({ "query": "load config sentinel", "path": root, "topK": 1 }),
        );
        assert_eq!(response["success"], true, "{response}");
        assert_eq!(
            response["semantic_status"], "external_unindexed",
            "{response}"
        );
        assert_eq!(
            response["results_list_envelope"]["reason"], "cap",
            "{response}"
        );
        let reply = crate::ndjson_text::build_ndjson_text(
            response["text"].as_str().unwrap(),
            &response,
            Some(crate::list_surfaces::search::SEARCH_LIST_ID),
            false,
        );
        let expected = "shown 1 of ≥2 results (cap) · narrow: offset, topK, path, includeTests";
        assert_eq!(reply.lines().last(), Some(expected));
        let response = Response::success("scan", response);
        let reply = crate::subc_format::format_response("search", &response, false);
        assert_eq!(reply.lines().last(), Some(expected));
    }

    #[test]
    fn pattern_alone_runs_the_ranked_regex_route_and_never_escalates() {
        let (_dir, root) = project();
        let ctx = context(&root);
        let response = search(&ctx, serde_json::json!({ "pattern": "load_config" }));
        assert_eq!(response["success"], true, "{response}");
        assert_eq!(response["interpreted_as"], "regex");
        assert_eq!(response["pattern"], "load_config");
        assert_eq!(
            file_names(&response),
            ["loader.rs", "cli.rs", "main.rs"],
            "the defining file first, one result per file"
        );
        for (offset, expected) in ["loader.rs", "cli.rs", "main.rs"].into_iter().enumerate() {
            let page = search(
                &ctx,
                serde_json::json!({ "pattern": "load_config", "topK": 1, "offset": offset }),
            );
            assert_eq!(file_names(&page), [expected]);
            if offset == 2 {
                assert!(page["results_list_envelope"].is_null(), "{page}");
                continue;
            }
            assert_eq!(
                page["results_list_envelope"]["unit"], "ranked results",
                "{page}"
            );
            let rendered = crate::ndjson_text::build_ndjson_text(
                page["text"].as_str().unwrap(),
                &page,
                Some(crate::list_surfaces::search::SEARCH_LIST_ID),
                false,
            );
            assert_eq!(
                rendered.lines().last(),
                Some(
                    "shown 1 of 3 ranked results (cap) · narrow: offset, topK, path, includeTests"
                )
            );
        }

        // A pattern that matches nothing is reported as such; it is not re-run
        // as prose the way an auto-routed regex query is.
        let none = search(
            &ctx,
            serde_json::json!({ "pattern": "no_such_identifier_x" }),
        );
        assert_eq!(none["success"], true, "{none}");
        assert!(none.get("zero_result_escalation").is_none(), "{none}");
        assert_eq!(none["results"].as_array().expect("results").len(), 0);
        assert!(
            none["text"]
                .as_str()
                .expect("text")
                .contains("[pattern: no match]"),
            "{none}"
        );
    }

    /// With no semantic lane (the index is off here) and no leading query
    /// result that mentions the name, the pattern is the strongest evidence:
    /// its definition is admitted right after the query's own results here,
    /// which are all exact-tier, and every result is labelled by explicit
    /// membership.
    #[test]
    fn split_request_admits_the_definition_when_the_query_has_no_semantic_lane() {
        let (_dir, root) = project();
        let ctx = context(&root);
        let response = search(
            &ctx,
            serde_json::json!({ "query": "scheduler drains the work queue", "pattern": "load_config" }),
        );
        assert_eq!(response["success"], true, "{response}");
        assert_eq!(response["interpreted_as"], "split");
        let alone = search(
            &ctx,
            serde_json::json!({ "query": "scheduler drains the work queue" }),
        );
        let mut expected = file_names(&alone);
        expected.push("loader.rs".to_string());
        assert_eq!(file_names(&response), expected, "{response}");
        for result in response["results"].as_array().expect("results") {
            let name = result["file"].as_str().expect("file");
            let by = if name.ends_with("loader.rs") {
                "pattern"
            } else {
                "query"
            };
            assert_eq!(result["matched_by"], by, "{result}");
        }
        let text = response["text"].as_str().expect("text");
        // The summary line renders the definition site the way every result
        // path in the reply is rendered: with the platform's separator.
        let site = Path::new("src").join("loader.rs");
        assert!(
            text.starts_with(&format!(
                "[pattern `load_config`: 3 files matched the regex; defined in {}:1]",
                site.display()
            )),
            "{text}"
        );
        // The semantic lane is off here, so the reply is incomplete; its
        // status word is the query-only one for an index configured off.
        assert_eq!(response["status"], "ready");
        assert_eq!(response["complete"], false);
        assert_eq!(response["pattern_summary"]["files_matched"], 3);
        assert_eq!(response["pattern_summary"]["definition_files"], 1);
    }

    #[test]
    fn reply_quality_split_row_uses_the_header_definition_and_first_mention() {
        let (_dir, root) = project();
        std::fs::write(
            root.join("src/loader.rs"),
            "fn apply() {\n    load_config();\n}\n\npub fn load_config() {\n    load_from_disk();\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/cli.rs"),
            "fn run() {\n    load_config();\n}\n\nfn schedule() {\n    // scheduler drains the work queue\n    load_config();\n}\n",
        )
        .unwrap();
        let ctx = context(&root);
        let response = search(
            &ctx,
            serde_json::json!({"query": "scheduler drains the work queue", "pattern": "load_config"}),
        );
        let text = response["text"].as_str().expect("text");
        let site = Path::new("src").join("loader.rs");
        assert!(
            text.contains(&format!("defined in {}:5", site.display())),
            "{text}"
        );
        let rows = response["results"].as_array().expect("results");
        for (file, symbol, start, end) in
            [("loader.rs", "load_config", 5, 7), ("cli.rs", "run", 1, 3)]
        {
            let row = rows
                .iter()
                .find(|row| row["file"].as_str().unwrap().ends_with(file))
                .expect(file);
            assert_eq!(row["name"], symbol, "{row}");
            assert_eq!(row["start_line"], start, "{row}");
            assert_eq!(row["end_line"], end, "{row}");
        }
    }

    #[test]
    fn reply_quality_search_hides_test_vectors_unless_requested() {
        let (_dir, root) = project();
        let vectors = root.join("test-vectors/load-samples");
        std::fs::create_dir_all(&vectors).unwrap();
        std::fs::write(vectors.join("README.md"), "Example for load_config\n").unwrap();
        let ctx = context(&root);
        for include_tests in [true, false] {
            let response = search(
                &ctx,
                serde_json::json!({"pattern": "load_config", "includeTests": include_tests}),
            );
            let names = file_names(&response);
            assert!(names.iter().any(|name| name == "loader.rs"), "{response}");
            assert_eq!(
                names.iter().any(|name| name == "README.md"),
                include_tests,
                "{response}"
            );
        }
    }

    #[test]
    fn reply_quality_search_hides_untargeted_checksum_manifests() {
        let (_dir, root) = project();
        let releases = root.join("releases");
        std::fs::create_dir_all(&releases).unwrap();
        let checksums = [
            "SHA256SUMS",
            "SHA512SUMS",
            "MD5SUMS",
            "release.sha256",
            "release.sha512",
        ];
        for name in checksums {
            std::fs::write(releases.join(name), "1b466  load_config\n").unwrap();
        }
        std::fs::write(root.join("Cargo.lock"), "1b466  load_config\n").unwrap();
        let ctx = context(&root);
        for field in ["pattern", "query"] {
            let response = search(
                &ctx,
                serde_json::json!({(field): "load_config", "includeTests": true}),
            );
            let names = file_names(&response);
            assert!(names.iter().any(|name| name == "loader.rs"), "{response}");
            if field == "pattern" {
                assert!(names.iter().any(|name| name == "Cargo.lock"), "{response}");
            }
            for name in checksums {
                assert!(
                    !names.iter().any(|found| found == name),
                    "{name}: {response}"
                );
            }
        }
        for target in ["releases", "releases/SHA256SUMS"] {
            let response = search(
                &ctx,
                serde_json::json!({"pattern": "load_config", "path": target}),
            );
            assert!(
                file_names(&response)
                    .iter()
                    .any(|name| name == "SHA256SUMS"),
                "{target}: {response}"
            );
        }
    }

    /// A split reply describes a semantic lane that is not ready in the same
    /// words and with the same `semantic_status` as a query-only reply against
    /// the same index, because both take the wording from one function.
    #[test]
    fn split_and_query_only_replies_word_a_not_ready_semantic_lane_the_same() {
        let (_dir, root) = project();
        let ctx = context(&root);
        let statuses = [
            SemanticIndexStatus::Building {
                stage: "embedding".to_string(),
                files: None,
                entries_done: None,
                entries_total: None,
            },
            SemanticIndexStatus::Failed("model file is corrupt".to_string()),
            SemanticIndexStatus::Disabled,
        ];
        for status in statuses {
            *ctx.semantic_index_status()
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = status.clone();
            let query_only = search(
                &ctx,
                serde_json::json!({ "query": "scheduler drains the work queue" }),
            );
            let split = search(
                &ctx,
                serde_json::json!({
                    "query": "scheduler drains the work queue",
                    "pattern": "load_config",
                }),
            );
            assert_eq!(query_only["success"], true, "{query_only}");
            assert_eq!(split["success"], true, "{split}");
            assert_eq!(
                split["semantic_status"], query_only["semantic_status"],
                "{status:?}"
            );
            let query_text = query_only["text"].as_str().expect("text");
            let split_text = split["text"].as_str().expect("text");
            let expected = semantic_lane_state(&ctx, semantic_status_label(&status), &status, 0)
                .opening_line();
            match expected {
                Some(line) => {
                    assert!(query_text.starts_with(&line), "{status:?}: {query_text}");
                    assert!(
                        split_text.lines().any(|candidate| candidate == line),
                        "{status:?}: split reply lacks `{line}`: {split_text}"
                    );
                }
                // Configured off: neither reply explains the lane.
                None => assert!(
                    matches!(status, SemanticIndexStatus::Disabled),
                    "{status:?}"
                ),
            }
            assert_eq!(split["status"], query_only["status"], "{status:?}");
            assert_eq!(split["complete"], false, "{status:?}");
        }
    }

    /// A pattern examination stopped by its file bound makes the list a lower
    /// bound: the envelope carries the budget cause even when every result
    /// fits, and the summary says how much was examined.
    #[test]
    fn a_bounded_pattern_examination_makes_the_split_reply_incomplete() {
        let (_dir, root) = project();
        let ctx = context(&root);
        regex_route::MAX_EXAMINED_FILES_OVERRIDE.with(|limit| limit.set(Some(1)));
        let response = search(
            &ctx,
            serde_json::json!({ "query": "scheduler drains the work queue", "pattern": "load_config" }),
        );
        regex_route::MAX_EXAMINED_FILES_OVERRIDE.with(|limit| limit.set(None));
        assert_eq!(response["success"], true, "{response}");
        assert_eq!(response["complete"], false);
        let envelope = &response["results_list_envelope"];
        assert_eq!(envelope["reason"], "budget", "{response}");
        assert_eq!(envelope["total"]["kind"], "at_least", "{response}");
        let text = response["text"].as_str().expect("text");
        assert!(text.contains("examined 1 of 3 candidate files"), "{text}");
        assert_eq!(response["pattern_summary"]["examination_capped"], true);
    }

    fn semantic_hit(path: PathBuf, score: f32) -> SemanticResult {
        SemanticResult {
            name: path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or_default()
                .to_string(),
            file: path,
            qualified_name: None,
            kind: SymbolKind::Function,
            start_line: 0,
            end_line: 0,
            exported: false,
            snippet: String::new(),
            score,
            rank_score: score,
            cap_protected: false,
            source: "semantic",
        }
    }

    /// Paging a split request through the served engine path cuts every page
    /// from one canonical list: pages of 10, 25 and 50 at offsets on both
    /// sides of 20 agree with the full list, and no file appears twice even
    /// though many files are found by the pattern and by the prose.
    #[test]
    fn split_pages_are_cut_from_one_canonical_list() {
        let dir = tempfile::tempdir().expect("project");
        let root = std::fs::canonicalize(dir.path()).expect("canonical root");
        std::fs::create_dir_all(root.join("src")).expect("src");
        for index in 0..90 {
            let mut content = String::new();
            match index % 3 {
                0 => content.push_str(&format!("pub fn load_{index}() {{}}\n")),
                1 => content.push_str(&format!("fn use_{index}() {{ load_{index}(); }}\n")),
                _ => {}
            }
            if index % 2 == 0 {
                content.push_str("// the scheduler drains the work queue\n");
            }
            content.push_str(&format!("fn filler_{index}() {{}}\n"));
            std::fs::write(root.join(format!("src/f{index:03}.rs")), content).expect("write");
        }
        let ctx = context(&root);
        let compiled = match pattern_compile::compile(r"load_\d+", CompileOpts::default()) {
            CompileResult::Ok(compiled) => compiled,
            _ => panic!("pattern compiles"),
        };
        let patterns = split_query::PatternList::from_collection(
            regex_route_collection(&ctx, &compiled, false)
                .expect("ready index")
                .unwrap(),
            &root,
            r"load_\d+",
        );
        assert_eq!(patterns.len(), 60);
        let input = split_input(&patterns, HashMap::new(), None);
        // Semantic results in reverse file order, so the prose and pattern
        // orders disagree and many files carry contributions from both.
        let semantic = (0..90)
            .rev()
            .step_by(2)
            .enumerate()
            .map(|(rank, index)| {
                semantic_hit(
                    root.join(format!("src/f{index:03}.rs")),
                    0.9 - rank as f32 * 0.01,
                )
            })
            .collect::<Vec<_>>();
        let readiness = extensions::Readiness::new(false, true, true);
        let plan = split_query_plan(
            crate::commands::semantic_search::planner::install_defaults(),
            "scheduler drains the work queue",
            &readiness,
        );
        let serve = |offset: usize, top_k: usize| -> Vec<PathBuf> {
            let params = serde_json::json!({ "offset": offset, "topK": top_k });
            let page_request = paging::parse_public_page_request(&params).expect("page");
            run_engine_ranking(
                "split-paging-test",
                &ctx,
                &root,
                "scheduler drains the work queue",
                "scheduler drains the work queue",
                false,
                semantic.clone(),
                page_request,
                crate::commands::semantic_search::planner::install_defaults(),
                &plan,
                None,
                Some(&input),
            )
            .expect("ranking")
            .results
            .into_iter()
            .map(|result| result.file)
            .collect()
        };
        let full = serve(0, 100);
        let unique = full.iter().collect::<HashSet<_>>();
        assert_eq!(unique.len(), full.len(), "one entry per file");
        assert!(full.len() >= 45, "{}", full.len());
        for top_k in [10, 25, 50] {
            for offset in [0, 15, 19, 20, 21, 25] {
                let expected =
                    full[offset.min(full.len())..(offset + top_k).min(full.len())].to_vec();
                assert_eq!(
                    serve(offset, top_k),
                    expected,
                    "topK {top_k} offset {offset}"
                );
            }
        }
    }

    fn split_input<'a>(
        patterns: &'a split_query::PatternList,
        definition_cosines: HashMap<PathBuf, f32>,
        top_cosine: Option<f32>,
    ) -> SplitEngineInput<'a> {
        SplitEngineInput {
            patterns,
            identity: split_query::SplitListIdentity {
                pattern: patterns.pattern.clone(),
                case_insensitive: false,
            },
            definition_cosines,
            top_cosine,
        }
    }

    fn collect_patterns(ctx: &AppContext, root: &Path, pattern: &str) -> split_query::PatternList {
        let compiled = match pattern_compile::compile(pattern, CompileOpts::default()) {
            CompileResult::Ok(compiled) => compiled,
            _ => panic!("pattern compiles"),
        };
        split_query::PatternList::from_collection(
            regex_route_collection(ctx, &compiled, false)
                .expect("ready index")
                .unwrap(),
            root,
            pattern,
        )
    }

    fn ranked_files(
        ctx: &AppContext,
        root: &Path,
        prose: &str,
        semantic: &[SemanticResult],
        split: Option<&SplitEngineInput<'_>>,
        offset: usize,
        top_k: usize,
    ) -> Vec<PathBuf> {
        let readiness = extensions::Readiness::new(false, true, true);
        let extensions = crate::commands::semantic_search::planner::install_defaults();
        let mut plan = split_query_plan(extensions, prose, &readiness);
        if split.is_none() {
            plan.selected_lanes
                .retain(|lane| *lane != SearchLaneKind::PatternDefinition);
            plan.executed_callbacks
                .retain(|lane| *lane != SearchLaneKind::PatternDefinition);
        }
        let params = serde_json::json!({ "offset": offset, "topK": top_k });
        let page_request = paging::parse_public_page_request(&params).expect("page");
        run_engine_ranking(
            "split-ranking-test",
            ctx,
            root,
            prose,
            prose,
            false,
            semantic.to_vec(),
            page_request,
            extensions,
            &plan,
            None,
            split,
        )
        .expect("ranking")
        .results
        .into_iter()
        .map(|result| result.file)
        .collect()
    }

    /// The base order of a split request is the query-only ranking, exact
    /// tier included: with a pattern that adds no selective evidence, the
    /// engine returns exactly the query-only order, and the served reply lists
    /// exactly the files a query-only reply lists.
    #[test]
    fn the_base_order_is_the_query_only_order() {
        let dir = tempfile::tempdir().expect("project");
        let root = std::fs::canonicalize(dir.path()).expect("canonical root");
        std::fs::create_dir_all(root.join("src")).expect("src");
        // Files with the query's words scattered, and two with the phrase
        // itself, which the exact tier puts first in a query-only ranking.
        for index in 0..12 {
            let text = if index % 5 == 4 {
                "// how the scheduler drains the work queue\n".to_string()
            } else {
                format!("// scheduler {index} work and queue drains\n")
            };
            std::fs::write(root.join(format!("src/f{index:02}.rs")), text).expect("write");
        }
        let ctx = context(&root);
        let semantic = (0..12)
            .map(|index| {
                semantic_hit(
                    root.join(format!("src/f{index:02}.rs")),
                    0.9 - index as f32 * 0.01,
                )
            })
            .collect::<Vec<_>>();
        let prose = "how the scheduler drains the work queue";
        let query_only = ranked_files(&ctx, &root, prose, &semantic, None, 0, 50);
        // The exact tier leads the query-only order (the guard below fails if
        // split requests stop running it).
        assert!(
            query_only[..2]
                .iter()
                .all(|path| path.ends_with("f04.rs") || path.ends_with("f09.rs")),
            "{query_only:?}"
        );
        let patterns = collect_patterns(&ctx, &root, "no_such_name_anywhere");
        let input = split_input(&patterns, HashMap::new(), None);
        assert_eq!(
            ranked_files(&ctx, &root, prose, &semantic, Some(&input), 0, 50),
            query_only
        );

        // End to end: the served split reply lists the query-only reply's files.
        let alone = search(&ctx, serde_json::json!({ "query": prose }));
        let split = search(
            &ctx,
            serde_json::json!({ "query": prose, "pattern": "no_such_name_anywhere" }),
        );
        assert_eq!(file_names(&split), file_names(&alone), "{split}");
    }

    /// The reordered first block is frozen before paging: with a definition
    /// the query did not enumerate placed right after the leading result that
    /// mentions its name, pages of 10, 25 and 50 at offsets on both sides of
    /// 20 are all cut from the same order.
    #[test]
    fn a_reordered_first_block_keeps_every_page_on_one_order() {
        let dir = tempfile::tempdir().expect("project");
        let root = std::fs::canonicalize(dir.path()).expect("canonical root");
        std::fs::create_dir_all(root.join("src")).expect("src");
        for index in 0..70 {
            // Some of the query's words but never all of them, so no file has
            // the phrase or a window of every word and none is in the exact
            // tier, which keeps its place ahead of every reordering.
            let mut content = format!("// scheduler {index} drains work\n");
            // f066 is among the leading query results and calls the name.
            if index % 11 == 0 {
                content.push_str("fn caller() { load_unique_marker(); }\n");
            }
            std::fs::write(root.join(format!("src/f{index:03}.rs")), content).expect("write");
        }
        std::fs::write(
            root.join("src/zz_defines.rs"),
            "pub fn load_unique_marker() {}\n",
        )
        .expect("write");
        let ctx = context(&root);
        let patterns = collect_patterns(&ctx, &root, "load_unique_marker");
        let defines = root.join("src/zz_defines.rs");
        let input = split_input(&patterns, HashMap::new(), Some(0.9));
        let semantic = (0..70)
            .rev()
            .enumerate()
            .map(|(rank, index)| {
                semantic_hit(
                    root.join(format!("src/f{index:03}.rs")),
                    0.9 - rank as f32 * 0.005,
                )
            })
            .collect::<Vec<_>>();
        let prose = "the scheduler drains the work queue";
        let full = ranked_files(&ctx, &root, prose, &semantic, Some(&input), 0, 100);
        let query_only = ranked_files(&ctx, &root, prose, &semantic, None, 0, 100);
        assert_ne!(full, query_only, "the pattern reordered the first block");
        let rank = |path: &Path| full.iter().position(|candidate| candidate == path);
        let host = full
            .iter()
            .position(|path| {
                std::fs::read_to_string(path)
                    .is_ok_and(|text| text.contains("load_unique_marker();"))
            })
            .expect("a mentioning result is listed");
        assert_eq!(rank(&defines), Some(host + 1), "{full:?}");
        assert_eq!(full.iter().collect::<HashSet<_>>().len(), full.len());
        for top_k in [10, 25, 50] {
            for offset in [0, 1, 15, 19, 20, 21, 25] {
                let expected =
                    full[offset.min(full.len())..(offset + top_k).min(full.len())].to_vec();
                assert_eq!(
                    ranked_files(&ctx, &root, prose, &semantic, Some(&input), offset, top_k),
                    expected,
                    "topK {top_k} offset {offset}"
                );
            }
        }
    }

    /// End to end, with the call graph never consulted: the definition of the
    /// named function goes right after the leading query result that calls
    /// it, marked as supporting that result, and the caller keeps or improves
    /// its place.
    #[test]
    fn a_definition_is_placed_after_the_query_result_that_calls_it() {
        let dir = tempfile::tempdir().expect("project");
        let root = std::fs::canonicalize(dir.path()).expect("canonical root");
        std::fs::create_dir_all(root.join("src")).expect("src");
        for index in 0..8 {
            let mut content = format!("// scheduler {index} drains work\n");
            if index == 3 {
                content.push_str("fn exit() { drain_now(); }\n");
            }
            std::fs::write(root.join(format!("src/p{index}.rs")), content).expect("write");
        }
        std::fs::write(root.join("src/defines.rs"), "pub fn drain_now() {}\n").expect("write");
        let ctx = context(&root);
        let prose = "the scheduler drains the work queue";
        let alone = search(&ctx, serde_json::json!({ "query": prose }));
        let reply = search(
            &ctx,
            serde_json::json!({ "query": prose, "pattern": "drain_now" }),
        );
        assert_eq!(reply["success"], true, "{reply}");
        let files = file_names(&reply);
        let caller = files
            .iter()
            .position(|name| name == "p3.rs")
            .expect("caller");
        let caller_alone = file_names(&alone)
            .iter()
            .position(|name| name == "p3.rs")
            .expect("caller alone");
        assert!(caller <= caller_alone, "{files:?}");
        assert_eq!(
            files.get(caller + 1).map(String::as_str),
            Some("defines.rs"),
            "{files:?}"
        );
        let definition = &reply["results"][caller + 1];
        assert!(
            definition["supports"]
                .as_str()
                .is_some_and(|host| host.ends_with("p3.rs")),
            "{definition}"
        );
        assert!(reply.get("callgraph_bridge").is_none(), "{reply}");
    }
}
