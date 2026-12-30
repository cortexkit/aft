//! Explicit patterns against another Git project with no checkout in the index
//! store use the same ranking engines as the current project. The pattern is
//! scanned in the named file or over the files a bounded walk finds, and the
//! query is ranked over an in-memory index of as many of them as time allows.

use super::*;
use crate::data_layer::host::IndexHost;

/// The end of the coverage sentence when the query, if there is one, was
/// ranked over every file the pattern was checked in.
const SEARCHED_ADMITTED_FILES: &str =
    "the pattern and query were searched over the text files admitted by that scan";

pub(super) struct Corpus<'a> {
    matches: crate::search_index::GrepFileCollection,
    pub index: Arc<SearchIndex>,
    pub generation: GenerationToken,
    check: external_disk_check::DiskCheck,
    root: &'a Path,
}

impl Corpus<'_> {
    /// Every file the pattern matched, and how far its scan got.
    pub(super) fn matches(&self) -> crate::search_index::GrepFileCollection {
        self.matches.clone()
    }

    /// Another project has no meaning index outside the index store.
    fn semantic_index(&self, _ctx: &AppContext) -> Option<&SemanticIndex> {
        None
    }

    pub(super) fn semantic_results(
        &self,
        ctx: &AppContext,
        prose: &str,
        include_tests: bool,
        plan: &extensions::LanePlan<'_>,
    ) -> SplitSemantic {
        let Some(index) = self.semantic_index(ctx) else {
            return SplitSemantic::unavailable(
                "unavailable",
                "Semantic search is not available for the external root; lexical engine results follow.",
            );
        };
        if !plan.contains(SearchLaneKind::Semantic) {
            let mut semantic = SplitSemantic::unavailable("ready", "");
            semantic.gap = None;
            semantic.served = true;
            return semantic;
        }
        let pin = index.fingerprint().and_then(|fp| fp.synapse_default_pin());
        let vector =
            match embed_query_for_dimension(prose, ctx, Some(index.dimension()), pin.as_ref()) {
                Ok(vector) => vector,
                Err(error) => return SplitSemantic::from_gap(semantic_embed_gap(&error)),
            };
        let mut results = index.search_filtered(
            &vector,
            SEMANTIC_ENUMERATION_LIMIT.saturating_add(1),
            |file| path_allowed_by_include_tests(file, self.root, include_tests),
        );
        results.retain(|result| result.file.is_file());
        let more_available = results.len() > SEMANTIC_ENUMERATION_LIMIT;
        results.truncate(SEMANTIC_ENUMERATION_LIMIT);
        rerank_semantic_candidates(&mut results, &query_shape::classify(prose), prose);
        SplitSemantic {
            results,
            more_available,
            status: "ready",
            gap: None,
            served: true,
            query_vector: Some(vector),
            not_ready: None,
            checkout_gaps: None,
            data_meaning: None,
            off: None,
        }
    }

    pub(super) fn cosines(
        &self,
        ctx: &AppContext,
        vector: &[f32],
        paths: &[PathBuf],
    ) -> HashMap<PathBuf, f32> {
        let Some(index) = self.semantic_index(ctx) else {
            return HashMap::new();
        };
        paths
            .iter()
            .filter_map(|path| {
                index
                    .search_filtered(vector, 1, |file| file == path.as_path())
                    .first()
                    .map(|result| (path.clone(), result.score))
            })
            .collect()
    }

    fn disclose(&self, response: &mut Response, semantic_served: bool) {
        let _ = semantic_served;
        let folder = folder_scope::folder();
        let searched =
            aft_base::windows_path::display_path_text(folder.as_deref().unwrap_or(self.root));
        if response.success {
            let Some(data) = response.data.as_object_mut() else {
                return;
            };
            let check = &self.check;
            // Without this word the count would read as every file on disk.
            let files = if check.tests_left_out > 0 {
                format!("{} non-test files", check.files_examined)
            } else {
                format!("{} files", check.files_examined)
            };
            let time_limit = |reached| {
                if reached {
                    " before its time limit"
                } else {
                    ""
                }
            };
            let ranked = check.partly_ranked().map(|ranked| {
                format!(
                    "the query was ranked over {ranked} of them{}",
                    time_limit(check.ranking_time_limit_reached)
                )
            });
            let scan = match (check.verified(), ranked) {
                (true, None) => format!("checked all {files} on disk; {SEARCHED_ADMITTED_FILES}"),
                (true, Some(ranked)) => {
                    format!("checked the pattern in all {files} on disk; {ranked}")
                }
                (false, ranked) => format!(
                    "reached {files} on disk and resolved {}{} ({} not read; walk complete: {}); {}",
                    check.scanned,
                    time_limit(check.time_limit_reached),
                    check.not_scanned(),
                    check.walk_complete,
                    ranked.as_deref().unwrap_or(SEARCHED_ADMITTED_FILES),
                ),
            };
            let hint = aft_base::tool_gate::reply_tool_available("grep")
                .then(|| format!(" Use grep with path {searched} for an exhaustive check."))
                .unwrap_or_default();
            append_reply_paragraph(data, &format!("No AFT index is available for {searched}. The bounded lexical scan {scan}.{hint}"));
            data.insert("unindexed_scan".to_string(), self.check.to_json());
            if !self.check.verified() {
                data.insert("complete".to_string(), serde_json::json!(false));
                data.remove("pattern_coverage_complete");
            }
        }
        // A ranking bound also sets `engine_capped`; it says nothing about a
        // pattern that was checked in every file.
        if self.check.verified() {
            return;
        }
        if let Some(data) = response.data.as_object_mut() {
            if data
                .get("engine_capped")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
            {
                let hint = aft_base::tool_gate::reply_tool_available("grep")
                    .then(|| format!("; use grep with path {searched} for an exhaustive check"))
                    .unwrap_or_default();
                append_reply_paragraph(
                    data,
                    &format!("The pattern examination was bounded{hint}."),
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn handle(
    req: &RawRequest,
    ctx: &AppContext,
    page_request: paging::ValidatedPageRequest,
    extensions: &dyn extensions::SearchExtensions,
    prose: Option<&str>,
    pattern: &str,
    compiled: &pattern_compile::CompiledPattern,
    root: &Path,
) -> Response {
    let runtime_source = RuntimeReadinessSource { ctx };
    let mut readiness = extensions.sample_readiness(&extensions::Root::new(
        root,
        &runtime_source as &dyn extensions::ReadinessSource,
    ));
    if readiness.cancelled() || search_cancellation_requested() {
        return cancelled_search_response(req);
    }
    let include_tests = folder_scope::file().is_some()
        || req
            .params
            .get("include_tests")
            .or_else(|| req.params.get("includeTests"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
    let can_read = ctx.external_grep_member_check(&req.id, req.session(), Some(root));
    let checked = external_disk_check::collect_bounded_corpus(
        root,
        compiled,
        include_tests,
        prose.is_some(),
        can_read,
    );
    let generation = GenerationToken::new_with_str(&format!(
        "external:walk:{}",
        checked.applied_digest.as_deref().unwrap_or("empty"),
    ));
    if search_cancellation_requested() {
        return cancelled_search_response(req);
    }
    let corpus = Corpus {
        matches: checked.matches,
        index: checked.index,
        generation,
        check: checked.check,
        root,
    };
    readiness.lexical_index = true;
    let _attribution = crate::search_b2::embed_counter::install(req.id.clone());
    let (plan, mut response) = if let Some(prose) = prose {
        let plan = split_query_plan(extensions, prose, &readiness);
        handle_split_search(
            req,
            ctx,
            page_request,
            extensions,
            plan,
            root,
            prose,
            pattern,
            compiled,
            include_tests,
            Some(&corpus),
            None,
        )
    } else {
        let plan = extensions.plan(
            &SearchShape::Regex,
            &crate::commands::semantic_search::planner::lane_plan::no_query_facts(),
            &readiness,
        );
        let mut response = handle_grep_search(
            req,
            ctx,
            pattern,
            page_request.offset(),
            page_request.top_k(),
            &query_shape::classify(pattern),
            SearchMode::Regex,
            "external",
            Vec::new(),
            root,
            include_tests,
            page_request,
            extensions,
            &plan,
            Some(compiled),
            Some(&corpus),
            None,
        );
        if let Some(data) = response.data.as_object_mut() {
            data.insert("query".to_string(), serde_json::json!(""));
            data.insert("pattern".to_string(), serde_json::json!(pattern));
        }
        (plan, response)
    };
    if response.success {
        let metadata = ExternalBorrowMetadata::default();
        if let Some(data) = response.data.as_object_mut() {
            data.extend(
                external_response_extras(root, &metadata)
                    .as_object()
                    .unwrap()
                    .clone(),
            );
        }
        let semantic_served = plan.contains(SearchLaneKind::Semantic);
        corpus.disclose(&mut response, semantic_served);
        if let (Some(data), Some(index)) =
            (response.data.as_object_mut(), corpus.semantic_index(ctx))
        {
            disclose_skipped_semantic_rows(data, index);
        }
        attach_search_execution_metadata(
            &mut response,
            &plan,
            crate::search_b2::embed_counter::read(&req.id),
        );
    }
    response
}
