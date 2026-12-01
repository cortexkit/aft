use std::path::Path;
use std::time::Instant;

use crate::commands::callgraph_store_adapter::serialized_response_with_view;
use crate::commands::callgraph_store_adapter::{
    callers_result, disclose_macro_gaps, macro_gap_paths, note_callgraph_served,
    store_error_response,
};
use crate::context::AppContext;
use crate::protocol::{RawRequest, Response};
use crate::{slog_info, slog_warn};

/// Handle a `callers` request.
pub fn handle_callers(req: &RawRequest, ctx: &AppContext) -> Response {
    answer_callers(req, ctx)
}

fn answer_callers(req: &RawRequest, ctx: &AppContext) -> Response {
    let file = match req.params.get("file").and_then(|v| v.as_str()) {
        Some(f) => f,
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                "callers: missing required param 'file'",
            );
        }
    };

    let symbol = match req.params.get("symbol").and_then(|v| v.as_str()) {
        Some(s) => s,
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                "callers: missing required param 'symbol'",
            );
        }
    };

    let depth = req
        .params
        .get("depth")
        .and_then(|v| v.as_u64())
        .unwrap_or(1)
        .min(100) as usize;

    let target = match crate::commands::data_callgraph::scope::resolve(req, ctx, Path::new(file)) {
        Ok(target) => target,
        Err(resp) => return resp,
    };
    let file_path = target.path.as_path();

    let (snapshot, data_view) =
        match crate::commands::data_callgraph::ops_graph(&req.id, "callers", ctx, &target, None) {
            Ok(graph) => graph,
            Err(response) => return response,
        };
    let started = Instant::now();
    let include_tests = include_tests_param(req);
    let outcome =
        callers_result(&snapshot, file_path, symbol, depth, include_tests).and_then(|result| {
            let gaps = macro_gap_paths(&snapshot, &result.file)?;
            Ok((result, gaps))
        });
    if let Some(response) =
        crate::commands::data_callgraph::failed_reads(&req.id, "callers", data_view.as_ref())
    {
        return response;
    }
    let elapsed_ms = started.elapsed().as_millis();

    match outcome {
        Ok((result, gaps)) => {
            slog_info!(
                "callers: '{}' in {} → {} sites in {}ms",
                result.symbol,
                file_path.display(),
                result.total_callers,
                elapsed_ms
            );
            note_callgraph_served(
                ctx,
                "callers",
                elapsed_ms.min(u64::MAX as u128) as u64,
                "ok",
            );
            let mut response = serialized_response_with_view(
                &req.id,
                "callers",
                &result,
                data_view.as_ref(),
                &[file_path],
            );
            disclose_macro_gaps(&mut response, gaps);
            response
        }
        Err(error) => {
            slog_warn!(
                "callers: '{}' failed after {}ms: {}",
                symbol,
                elapsed_ms,
                error
            );
            store_error_response(&req.id, "callers", error)
        }
    }
}

fn include_tests_param(req: &RawRequest) -> bool {
    req.params
        .get("includeTests")
        .or_else(|| req.params.get("include_tests"))
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}
