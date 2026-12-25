use super::*;

pub(super) fn request_rust_analyzer_session(req: &RawRequest) -> RustAnalyzerSession {
    if req.worker_session() {
        RustAnalyzerSession::Worker
    } else {
        RustAnalyzerSession::Head
    }
}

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
    let _read_deny = ctx.read_deny_guard();
    let _shares = ctx.network_share_guard(&req.id);
    let _activity = ctx.lsp_diagnostics_activity();
    ctx.note_rust_analyzer_session(request_rust_analyzer_session(req));
    handle_inspect_payload(
        req,
        ctx,
        None,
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
        None,
    )
}

/// Register one inspect completion whose poll closure only observes the result channel.
pub fn handle_inspect_deferred(req: &RawRequest, ctx: Arc<AppContext>) -> DispatchOutcome {
    handle_inspect_deferred_with_reply_deadline(
        req,
        ctx,
        false,
        None,
        Some(request_rust_analyzer_session(req)),
    )
}

/// Prepare an inspect reply with the transport's restriction, deadline and caller policy.
pub fn handle_inspect_deferred_with_reply_deadline(
    req: &RawRequest,
    ctx: Arc<AppContext>,
    force_restrict: bool,
    reply_deadline: Option<Instant>,
    rust_analyzer_session: Option<RustAnalyzerSession>,
) -> DispatchOutcome {
    handle_inspect_deferred_with_clock(
        req,
        ctx,
        force_restrict,
        reply_deadline,
        rust_analyzer_session,
        Instant::now,
    )
}
