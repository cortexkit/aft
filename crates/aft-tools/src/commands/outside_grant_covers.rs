use std::path::PathBuf;

use serde::Deserialize;
use serde_json::json;

use crate::access_policy::{AccessOperation, GrantKind};
use crate::context::AppContext;
use crate::protocol::{RawRequest, Response};

#[derive(Deserialize)]
struct Params {
    path: PathBuf,
    operation: AccessOperation,
    kind: GrantKind,
}

pub fn handle(req: &RawRequest, ctx: &AppContext) -> Response {
    let raw = req.params.get("params").unwrap_or(&req.params);
    let Ok(params) = Params::deserialize(raw) else {
        return Response::error(&req.id, "invalid_request", "Invalid outside grant probe.");
    };
    let covered =
        ctx.saved_outside_grant_covers(&req.id, &params.path, params.operation, params.kind);
    Response::success(&req.id, json!({ "covered": covered }))
}
