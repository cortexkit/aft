use std::path::PathBuf;

use crate::context::AppContext;
use crate::protocol::{RawRequest, Response};

pub fn handle_trust_filter_project(req: &RawRequest, ctx: &AppContext) -> Response {
    let params = req.params.get("params").unwrap_or(&req.params);
    let project_root = match params.get("project_root").and_then(|value| value.as_str()) {
        Some(project_root) => PathBuf::from(project_root),
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                "trust_filter_project: missing required param 'project_root'",
            );
        }
    };
    if !project_root.exists() {
        return Response::error(
            &req.id,
            "path_not_found",
            format!("project_root not found: {}", project_root.display()),
        );
    }
    let storage_dir = match ctx.config().storage_dir.clone() {
        Some(storage_dir) => storage_dir,
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                "trust_filter_project: storage_dir is not configured",
            );
        }
    };

    let project = ctx.project_permission_lookup(&project_root);
    match crate::compress::trust::trust_project_for(&storage_dir, &project_root, project.id()) {
        Ok(()) => {
            aft_engine::engram_catalog::refresh_catalog(&storage_dir);
            ctx.reset_filter_registry();
            Response::success(&req.id, serde_json::json!({ "trusted": true }))
        }
        Err(error) => Response::error(&req.id, "trust_failed", error),
    }
}
