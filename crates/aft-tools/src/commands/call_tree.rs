use std::path::Path;

use crate::commands::callgraph_store_adapter::{
    call_tree_result, note_callgraph_served, serialized_response_with_view, store_error_response,
};
use crate::context::AppContext;
use crate::protocol::{RawRequest, Response};

/// Handle a `call_tree` request.
pub fn handle_call_tree(req: &RawRequest, ctx: &AppContext) -> Response {
    answer_call_tree(req, ctx)
}

fn answer_call_tree(req: &RawRequest, ctx: &AppContext) -> Response {
    let file = match req.params.get("file").and_then(|v| v.as_str()) {
        Some(f) => f,
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                "call_tree: missing required param 'file'",
            );
        }
    };

    let symbol = match req.params.get("symbol").and_then(|v| v.as_str()) {
        Some(s) => s,
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                "call_tree: missing required param 'symbol'",
            );
        }
    };

    let depth = req
        .params
        .get("depth")
        .and_then(|v| v.as_u64())
        .unwrap_or(5)
        .min(100) as usize;

    let target = match crate::commands::data_callgraph::scope::resolve(req, ctx, Path::new(file)) {
        Ok(target) => target,
        Err(resp) => return resp,
    };
    let file_path = target.path.as_path();

    let (snapshot, data_view) = match crate::commands::data_callgraph::ops_graph(
        &req.id,
        "call_tree",
        ctx,
        &target,
        None,
    ) {
        Ok(graph) => graph,
        Err(response) => return response,
    };
    let outcome = call_tree_result(
        &snapshot,
        file_path,
        symbol,
        depth,
        include_tests_param(req),
    );
    if let Some(response) =
        crate::commands::data_callgraph::failed_reads(&req.id, "call_tree", data_view.as_ref())
    {
        return response;
    }
    match outcome {
        Ok(tree) => {
            note_callgraph_served(ctx, "call_tree", 0, "ok");
            serialized_response_with_view(
                &req.id,
                "call_tree",
                &tree,
                data_view.as_ref(),
                &[file_path],
            )
        }
        Err(error) => store_error_response(&req.id, "call_tree", error),
    }
}

fn include_tests_param(req: &RawRequest) -> bool {
    req.params
        .get("includeTests")
        .or_else(|| req.params.get("include_tests"))
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}
