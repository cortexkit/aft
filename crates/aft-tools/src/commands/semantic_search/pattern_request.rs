use super::*;

/// Serve a request that carries a `pattern`. With `pattern` alone, the
/// pattern runs the ranked regex route (one result per matching file,
/// definitions first). With `query` beside it, the split-query plan runs (see
/// `split_query`). Neither consults the query-shape classifier that picks the
/// lanes for a query-only request.
pub(super) fn handle_pattern_request(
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
