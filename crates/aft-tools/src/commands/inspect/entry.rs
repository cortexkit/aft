use super::*;

pub(super) fn append_inspect_notes(
    payload: &mut Value,
    ctx: &AppContext,
    runtime_notes: &[String],
) {
    append_inspect_runtime_notes(payload, runtime_notes);
    if let Some(message) = crate::feature_status::disk_pause_detail(ctx) {
        if let Some(text) = payload["text"].as_str() {
            payload["text"] = serde_json::json!(text_gaps::before_gaps(text, &message));
        }
        payload["index_storage_note"] = serde_json::json!(message);
    }
}

pub fn handle_inspect(req: &RawRequest, ctx: &AppContext) -> Response {
    if let Some(reason) = ctx.cache_unavailable_reason() {
        return Response::error(&req.id, crate::root_cache::CACHE_DIR_UNAVAILABLE, reason);
    }
    let _activity = ctx.lsp_diagnostics_activity();
    if req.worker_session() {
        ctx.disable_rust_cargo_for_worker();
    }
    handle_inspect_payload(
        req,
        ctx,
        false,
        false,
        &[],
        &[],
        &[],
        &[],
        false,
        None,
        None,
        None,
        None,
        Vec::new(),
    )
}
