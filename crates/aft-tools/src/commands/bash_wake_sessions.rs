//! Standalone-only inventory for rebuilding a host Location's wake routes.

use serde_json::json;

use crate::context::AppContext;
use crate::protocol::{RawRequest, Response};

pub fn handle(req: &RawRequest, ctx: &AppContext) -> Response {
    let config = ctx.config();
    let Some(root) = config.project_root.as_deref() else {
        return Response::success(
            &req.id,
            json!({ "session_ids": [], "complete": true, "replay_pending": false }),
        );
    };
    // The standalone caller has already selected this root's AppContext. Do
    // not accept a root or a session selector from the request body.
    let background = ctx.bash_background();
    match background.wake_sessions() {
        Ok((session_ids, complete)) => Response::success(
            &req.id,
            json!({
                "session_ids": session_ids,
                "complete": complete,
                "replay_pending": background.project_replay_pending(
                    &crate::bash_background::task_storage_dir(ctx), root,
                ),
            }),
        ),
        Err(error) => Response::error(&req.id, "internal_error", error),
    }
}
