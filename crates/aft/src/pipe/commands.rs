//! Legacy command behavior retained in the shared dispatcher for compatibility.

use super::request::cancelled_deferred_response;
use aft::context::{AppContext, SemanticIndexStatus};
use aft::protocol::{EchoParams, RawRequest, Response};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) fn handle_ping(req: &RawRequest) -> Response {
    Response::success(&req.id, serde_json::json!({ "command": "pong" }))
}

pub(crate) fn handle_version(req: &RawRequest) -> Response {
    Response::success(
        &req.id,
        serde_json::json!({ "version": env!("CARGO_PKG_VERSION") }),
    )
}

pub(crate) fn handle_configure(req: &RawRequest, ctx: &AppContext) -> Response {
    aft::root_identity::key::bind_git::foreground(|| {
        let response = aft::commands::configure::handle_configure(req, ctx);
        if response.success {
            if let Some(retain) = req.params["retain_unrouted_completions"].as_bool() {
                ctx.bash_background()
                    .set_retain_unrouted_completions(retain);
            }
            aft::runtime_drain::standalone_root_configured(ctx);
        }
        response
    })
}

pub(crate) fn handle_semantic_search(req: &RawRequest, ctx: &AppContext) -> Response {
    if let Some(response) = wait_for_semantic_index_before_search(req, ctx) {
        response
    } else {
        aft::commands::semantic_search::handle_semantic_search(req, ctx)
    }
}

pub(crate) fn handle_bash_wake_sessions(req: &RawRequest, ctx: &AppContext) -> Response {
    aft::commands::bash_wake_sessions::handle(req, ctx)
}

pub(crate) fn handle_release_edit_registration(req: &RawRequest, ctx: &AppContext) -> Response {
    aft::edit_registration::handle_release(req, ctx)
}

fn cancelled_semantic_search_response(request_id: &str) -> Response {
    cancelled_deferred_response(request_id, "Search")
}

pub(crate) fn handle_echo(req: &RawRequest) -> Response {
    match <EchoParams as serde::Deserialize>::deserialize(&req.params) {
        Ok(params) => Response::success(&req.id, serde_json::json!({ "message": params.message })),
        Err(e) => Response::error(
            &req.id,
            "invalid_request",
            format!("echo: invalid params: {}", e),
        ),
    }
}

/// Optional readiness wait used by semantic-search test runs.
pub(super) fn wait_for_semantic_index_before_search(
    req: &RawRequest,
    ctx: &AppContext,
) -> Option<Response> {
    if std::env::var_os("AFT_WAIT_FOR_SEMANTIC_READY").is_none() || !ctx.config().indexes.semantic {
        return None;
    }

    let timeout_ms = std::env::var("AFT_WAIT_FOR_SEMANTIC_READY_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(600_000);
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);

    loop {
        if aft::executor::current_job_cancelled() {
            return Some(cancelled_semantic_search_response(&req.id));
        }

        match ctx
            .semantic_index_status()
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            SemanticIndexStatus::Ready { .. }
            | SemanticIndexStatus::Disabled
            | SemanticIndexStatus::Off(_)
            | SemanticIndexStatus::Failed(_) => return None,
            SemanticIndexStatus::Building { stage, .. } => {
                if Instant::now() >= deadline {
                    return Some(Response::error(
                        &req.id,
                        "semantic_index_timeout",
                        format!(
                            "semantic index did not become ready before semantic_search within {timeout_ms}ms (stage: {stage})"
                        ),
                    ));
                }
            }
        }

        let sleep_for = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(250));
        if let Some(cancellation) = aft::executor::current_job_cancellation() {
            if cancellation.wait_for_cancellation(sleep_for) {
                return Some(cancelled_semantic_search_response(&req.id));
            }
        } else {
            thread::sleep(sleep_for);
        }
    }
}

/// Test-only command: snapshot a file into the backup store.
///
/// Params: `file` (string, required) — path to snapshot.
/// Returns: `{ backup_id }`.
pub(crate) fn handle_snapshot(req: &RawRequest, ctx: &AppContext) -> Response {
    let file = match req.params.get("file").and_then(|v| v.as_str()) {
        Some(f) => f,
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                "snapshot: missing required param 'file'",
            );
        }
    };

    let path = match ctx.validate_path(&req.id, std::path::Path::new(file)) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let path = path.as_path();
    let mut backup = ctx.backup().lock();

    match backup.snapshot(req.session(), path, "manual snapshot") {
        Ok(id) => Response::success(&req.id, serde_json::json!({ "backup_id": id })),
        Err(e) => Response::error(&req.id, e.code(), e.to_string()),
    }
}
