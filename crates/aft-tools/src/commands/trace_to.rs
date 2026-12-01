use std::path::Path;

pub use crate::list_surfaces::trace;

use crate::commands::callgraph_store_adapter::{
    note_callgraph_served, serialized_value, store_error_response, trace_to_result,
};
use crate::context::AppContext;
use crate::protocol::{RawRequest, Response};

/// Handle a `trace_to` request.
pub fn handle_trace_to(req: &RawRequest, ctx: &AppContext) -> Response {
    answer_trace_to(req, ctx)
}

fn answer_trace_to(req: &RawRequest, ctx: &AppContext) -> Response {
    let file = match req.params.get("file").and_then(|v| v.as_str()) {
        Some(f) => f,
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                "trace_to: missing required param 'file'",
            );
        }
    };

    let symbol = match req.params.get("symbol").and_then(|v| v.as_str()) {
        Some(s) => s,
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                "trace_to: missing required param 'symbol'",
            );
        }
    };

    let depth = req
        .params
        .get("depth")
        .and_then(|v| v.as_u64())
        .unwrap_or(10)
        .min(100) as usize;

    let target = match crate::commands::data_callgraph::scope::resolve(req, ctx, Path::new(file)) {
        Ok(target) => target,
        Err(resp) => return resp,
    };
    let file_path = target.path.as_path();

    let (snapshot, data_view) =
        match crate::commands::data_callgraph::ops_graph(&req.id, "trace_to", ctx, &target, None) {
            Ok(graph) => graph,
            Err(response) => return response,
        };
    let outcome = trace_to_result(
        &snapshot,
        file_path,
        symbol,
        depth,
        include_tests_param(req),
    );
    if let Some(response) =
        crate::commands::data_callgraph::failed_reads(&req.id, "trace_to", data_view.as_ref())
    {
        return response;
    }
    match outcome {
        Ok(result) => {
            note_callgraph_served(ctx, "trace_to", 0, "ok");
            let envelope = trace::build_trace_to_envelope(
                result.paths.len(),
                result.total_paths,
                result.max_depth_reached,
                result.total_paths_is_lower_bound,
            );
            match serialized_value(&req.id, "trace_to", &result) {
                Ok(mut value) => {
                    trace::attach_trace_to_envelope(&mut value, envelope.as_ref());
                    crate::commands::callgraph_store_adapter::response_with_view(
                        Response::success(&req.id, value),
                        data_view.as_ref(),
                        &[file_path],
                    )
                }
                Err(response) => response,
            }
        }
        Err(error) => store_error_response(&req.id, "trace_to", error),
    }
}

fn include_tests_param(req: &RawRequest) -> bool {
    req.params
        .get("includeTests")
        .or_else(|| req.params.get("include_tests"))
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}
