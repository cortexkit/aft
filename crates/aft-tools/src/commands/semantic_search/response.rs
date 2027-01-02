use super::*;

/// Results of scanning another folder because its search index is unavailable.
pub(super) struct ExternalFallbackBody {
    pub(super) results: Vec<serde_json::Value>,
    pub(super) text: String,
    pub(super) walk_truncated: bool,
    pub(super) more_available: bool,
    pub(super) engine_capped: bool,
    pub(super) fully_degraded: bool,
    pub(super) envelope: Option<ListEnvelope>,
    pub(super) exact_sweep: Option<serde_json::Value>,
}

impl ExternalFallbackBody {
    pub(super) fn with_mixed(
        mut self,
        mixed: Option<document_lane::GrepPage>,
        offset: usize,
    ) -> Self {
        let Some(mixed) = mixed else { return self };
        self.more_available |= offset.saturating_add(mixed.results.len()) < mixed.total;
        let bounded = self.walk_truncated
            || self.engine_capped
            || self
                .envelope
                .as_ref()
                .is_some_and(|envelope| !matches!(envelope.total, Total::Exact(_)));
        self.envelope = Some(document_lane::page_envelope(
            mixed.shown,
            mixed.total,
            bounded,
        ));
        self.results = mixed.results;
        self.text = mixed.text;
        if let Some(coverage) = self
            .exact_sweep
            .as_ref()
            .and_then(|sweep| sweep["coverage"].as_str())
        {
            self.text.push_str("\n\n");
            self.text.push_str(coverage);
        }
        self
    }
}

pub(super) fn external_fallback_response(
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
    let mut response = search_response(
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
    );
    // The project's watcher says nothing about a folder outside the project.
    response.notices.read_from_disk = true;
    response
}

pub(super) fn search_response(req: &RawRequest, mut parts: SearchResponseParts<'_>) -> Response {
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
