use std::path::{Path, PathBuf};

use crate::commands::callgraph_store_adapter::{
    ensure_symbol_resolves, note_callgraph_served, serialized_value, store_error_response,
    trace_to_symbol_candidates, trace_to_symbol_result,
};
use crate::commands::data_callgraph::{ops_graph, scope};
use crate::context::AppContext;
use crate::file_kind::is_test_file;
use crate::protocol::{RawRequest, Response};

/// Handle a `trace_to_symbol` request.
pub fn handle_trace_to_symbol(req: &RawRequest, ctx: &AppContext) -> Response {
    answer_trace_to_symbol(req, ctx)
}

fn answer_trace_to_symbol(req: &RawRequest, ctx: &AppContext) -> Response {
    let file = match req.params.get("file").and_then(|v| v.as_str()) {
        Some(f) => f,
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                "trace_to_symbol: missing required param 'file'",
            );
        }
    };

    let symbol = match req.params.get("symbol").and_then(|v| v.as_str()) {
        Some(s) => s,
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                "trace_to_symbol: missing required param 'symbol'",
            );
        }
    };

    let to_symbol = match req.params.get("toSymbol").and_then(|v| v.as_str()) {
        Some(s) => s,
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                "trace_to_symbol: missing required param 'toSymbol'",
            );
        }
    };

    let depth = req
        .params
        .get("depth")
        .and_then(|v| v.as_u64())
        .unwrap_or(10)
        .min(16) as usize;

    let project_root = ctx.config().project_root.clone();

    let target = match scope::resolve(req, ctx, Path::new(file)) {
        Ok(target) => target,
        Err(resp) => return resp,
    };
    let file_path = target.path.as_path();
    let side = target.side.as_ref();
    let query_root = side.map(|family| family.root()).or(project_root.as_deref());

    let to_file_arg = req.params.get("toFile").and_then(|v| v.as_str());
    let to_file_path = if let Some(to_file) = to_file_arg {
        let requested_path = resolve_request_path(query_root, to_file);
        let missing = || {
            Response::error(
                &req.id,
                "to_file_not_found",
                format!("trace_to_symbol: toPath not found: {}", to_file),
            )
        };
        let validated = match side {
            Some(family) => {
                scope::validate_side_destination(req, ctx, &requested_path, family, missing)
            }
            None if !requested_path.exists() && !under_session_root(ctx, &requested_path) => {
                Err(missing())
            }
            // Check the read policy before existence, so a missing path
            // inside a denied folder is refused the same way as a present one.
            None => scope::validate_local(req, ctx, Path::new(to_file)).and_then(|path| {
                if requested_path.exists() {
                    Ok(path)
                } else {
                    Err(missing())
                }
            }),
        };
        match validated {
            Ok(path) => Some(path),
            Err(resp) => return resp,
        }
    } else {
        None
    };

    let graph = match ops_graph(
        req,
        "trace_to_symbol",
        ctx,
        &target,
        to_file_path.as_deref(),
    ) {
        Ok(graph) => graph,
        Err(response) => return response,
    };
    graph.answer(|| {
        let store = graph.reader();
        let queried = std::iter::once(file_path)
            .chain(to_file_path.as_deref())
            .collect::<Vec<_>>();
        let respond = |response| graph.respond(response, &queried);
        if let Err(error) = ensure_symbol_resolves(store, file_path, symbol) {
            return respond(store_error_response(&req.id, "trace_to_symbol", error));
        }

        let include_tests = include_tests_param(req);
        let target_candidates = match trace_to_symbol_candidates(store, to_symbol) {
            Ok(candidates) => candidates,
            Err(error) => return store_error_response(&req.id, "trace_to_symbol", error),
        };
        let target_candidates = if include_tests {
            target_candidates
        } else {
            target_candidates
                .into_iter()
                .filter(|candidate| !is_test_file(&candidate.file))
                .collect::<Vec<_>>()
        };

        if let Some(to_file_path) = to_file_path.as_deref() {
            if !target_candidates.iter().any(|candidate| {
                trace_candidate_matches_file(query_root, &candidate.file, to_file_path)
            }) {
                let candidates_json =
                    match serialized_value(&req.id, "trace_to_symbol candidates", &target_candidates) {
                        Ok(value) => value,
                        Err(response) => return response,
                    };
                return respond(Response::error_with_data(
                    &req.id,
                    "target_symbol_not_in_file",
                    format!(
                        "trace_to_symbol: target symbol '{}' is not defined in toPath: {}",
                        to_symbol,
                        to_file_arg.unwrap_or("<unknown>")
                    ),
                    serde_json::json!({ "candidates": candidates_json }),
                ));
            }
        } else {
            match target_candidates.len() {
                0 => {
                    return respond(Response::error(
                        &req.id,
                        "target_symbol_not_found",
                        format!("trace_to_symbol: target symbol '{}' not found", to_symbol),
                    ));
                }
                1 => {}
                _ => {
                    let candidates_json = match serialized_value(
                        &req.id,
                        "trace_to_symbol candidates",
                        &target_candidates,
                    ) {
                        Ok(value) => value,
                        Err(response) => return response,
                    };
                    return respond(Response::error_with_data(
                        &req.id,
                        "ambiguous_target",
                        format!(
                            "trace_to_symbol: target symbol '{}' exists in multiple files; pass 'toPath' to disambiguate",
                            to_symbol
                        ),
                        serde_json::json!({ "candidates": candidates_json }),
                    ));
                }
            }
        }

        let outcome = trace_to_symbol_result(
            store,
            file_path,
            symbol,
            to_symbol,
            to_file_path.as_deref(),
            depth,
            include_tests,
        );
        if let Some(response) = graph.failed_reads(&req.id, "trace_to_symbol") {
            return response;
        }
        match outcome {
            Ok(result) => {
                note_callgraph_served(ctx, "trace_to_symbol", 0, "ok");
                graph.serialize(
                    &req.id,
                    "trace_to_symbol",
                    &result,
                    &queried,
                )
            }
            Err(error) => store_error_response(&req.id, "trace_to_symbol", error),
        }
    })
}

fn include_tests_param(req: &RawRequest) -> bool {
    req.params
        .get("includeTests")
        .or_else(|| req.params.get("include_tests"))
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

fn resolve_request_path(project_root: Option<&Path>, file: &str) -> PathBuf {
    let path = Path::new(file);
    if path.is_relative() {
        project_root
            .map(|root| root.join(path))
            .unwrap_or_else(|| path.to_path_buf())
    } else {
        path.to_path_buf()
    }
}

/// Whether `path` names a location under the session's project root, by its
/// spelling: a missing file cannot be resolved through symbolic links.
fn under_session_root(ctx: &AppContext, path: &Path) -> bool {
    let Some(root) = ctx.config().project_root.clone() else {
        return false;
    };
    let path = crate::path_identity::normalize_path(path);
    path.starts_with(&root) || std::fs::canonicalize(&root).is_ok_and(|root| path.starts_with(root))
}

fn trace_candidate_matches_file(
    project_root: Option<&Path>,
    candidate_file: &str,
    target_file: &Path,
) -> bool {
    let candidate_path = resolve_request_path(project_root, candidate_file);
    canonicalize_for_compare(&candidate_path) == canonicalize_for_compare(target_file)
}

fn canonicalize_for_compare(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}
