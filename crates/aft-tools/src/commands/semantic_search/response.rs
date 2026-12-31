use super::*;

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
