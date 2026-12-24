use serde::Deserialize;
use serde_json::json;

use crate::context::AppContext;
use crate::protocol::{RawRequest, Response};
use crate::repeat_state::RepeatOutput;
use crate::response_finalize::repeat_breaker::output_hash;

#[derive(Deserialize)]
struct Params {
    #[serde(default)]
    ask_token: Option<String>,
    #[serde(default)]
    message: String,
    #[serde(default)]
    bash_watch_available: Option<bool>,
}

/// Settle a permission ask that the host terminated with a refusal (user
/// denied, host rule denied, no permission UI, or negotiation stalled).
///
/// Requires the engine-issued `ask_token` from the denied `permission_required`
/// response. Settling an already-settled or unknown token is a no-op so
/// duplicate or untrusted calls cannot fabricate or double-count observations.
pub fn handle(req: &RawRequest, ctx: &AppContext) -> Response {
    let raw = req.params.get("params").unwrap_or(&req.params);
    let Ok(params) = Params::deserialize(raw) else {
        return Response::error(
            &req.id,
            "invalid_request",
            "Invalid repeat_permission_denied parameters.",
        );
    };
    let Some(ask_token) = params
        .ask_token
        .as_deref()
        .filter(|token| !token.is_empty())
    else {
        return Response::success(&req.id, json!({}));
    };
    let output = RepeatOutput {
        text_hash: output_hash(&params.message),
        attachment_hash: None,
    };
    let session_id = req.session();
    let intervention = ctx.repeat_breaker().settle_permission_denial_at(
        session_id,
        ask_token,
        output,
        std::time::Instant::now(),
    );
    let Some(intervention) = intervention else {
        return Response::success(&req.id, json!({}));
    };
    let worker_session = req.worker_session();
    let bash_watch_available = params.bash_watch_available.unwrap_or(worker_session);
    let mut reminder = String::new();
    crate::response_finalize::append_repeat_breaker_reminder(
        &mut reminder,
        session_id,
        &intervention,
        worker_session,
        bash_watch_available,
    );
    Response::success(&req.id, json!({ "reminder": reminder }))
}
