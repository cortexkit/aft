use std::path::Path;

use crate::commands::callgraph_store_adapter::{
    note_callgraph_served, serialized_value, store_error_response, trace_data_result,
};
use crate::commands::trace_to::trace;
use crate::context::AppContext;
use crate::protocol::{RawRequest, Response};

/// Handle a `trace_data` request.
///
/// Traces how an expression flows through variable assignments within a
/// function body and across function boundaries via argument-to-parameter
/// matching. Destructuring, spread, and unresolved calls produce approximate
/// hops and stop tracking.
///
/// Expects:
/// - `file` (string, required) — path to the source file containing the symbol
/// - `symbol` (string, required) — name of the function containing the expression
/// - `expression` (string, required) — the expression/variable name to track
/// - `depth` (number, optional, default 5) — maximum cross-file hop depth
///
/// Returns `TraceDataResult` with fields: `expression`, `origin_file`,
/// `origin_symbol`, `hops` (array of DataFlowHop), `depth_limited`.
///
/// Returns error if:
/// - required params missing
/// - call graph not initialized (configure not called)
/// - symbol not found in the file
pub fn handle_trace_data(req: &RawRequest, ctx: &AppContext) -> Response {
    answer_trace_data(req, ctx)
}

fn answer_trace_data(req: &RawRequest, ctx: &AppContext) -> Response {
    let file = match req.params.get("file").and_then(|v| v.as_str()) {
        Some(f) => f,
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                "trace_data: missing required param 'file'",
            );
        }
    };

    let symbol = match req.params.get("symbol").and_then(|v| v.as_str()) {
        Some(s) => s,
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                "trace_data: missing required param 'symbol'",
            );
        }
    };

    let expression = match req.params.get("expression").and_then(|v| v.as_str()) {
        Some(e) => e,
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                "trace_data: missing required param 'expression'",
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

    let graph =
        match crate::commands::data_callgraph::ops_graph(req, "trace_data", ctx, &target, None) {
            Ok(graph) => graph,
            Err(response) => return response,
        };
    graph.answer(|| {
        // A side-copy graph can read records from another checkout. Don't
        // install its table in this root's long-lived parser cache.
        let origin = crate::parser::SharedSymbolCache::default();
        let cache = if crate::data_layer::outline::warm_file(graph.view(), &origin, file_path) {
            origin
        } else {
            ctx.symbol_cache()
        };
        let outcome =
            trace_data_result(graph.reader(), file_path, symbol, expression, depth, cache);
        if let Some(response) = graph.failed_reads(&req.id, "trace_data") {
            return response;
        }
        match outcome {
            Ok(result) => {
                note_callgraph_served(ctx, "trace_data", 0, "ok");
                let envelope =
                    trace::build_trace_data_envelope(result.hops.len(), result.depth_limited);
                match serialized_value(&req.id, "trace_data", &result) {
                    Ok(mut value) => {
                        trace::attach_trace_data_envelope(&mut value, envelope.as_ref());
                        graph.respond(Response::success(&req.id, value), &[file_path])
                    }
                    Err(response) => response,
                }
            }
            Err(error) => store_error_response(&req.id, "trace_data", error),
        }
    })
}
