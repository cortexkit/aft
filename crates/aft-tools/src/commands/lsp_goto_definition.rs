use std::path::Path;

use serde::Deserialize;

use lsp_types::request::GotoDefinition;
use lsp_types::{GotoDefinitionResponse, Location, LocationLink};

use crate::context::AppContext;
use crate::lsp::position::{build_text_document_position, lsp_range_to_aft, uri_to_path};
use crate::protocol::{RawRequest, Response};

#[derive(Debug, Deserialize)]
struct LspGotoDefinitionParams {
    file: String,
    line: u32,
    character: u32,
}

/// Handle an `lsp_goto_definition` request.
///
/// Params:
///   - `file` (string, required) — source file path
///   - `line` (integer, required, 1-based) — cursor line
///   - `character` (integer, required, 0-based) — cursor column
///
/// Returns: `{ definitions: [{ file, line, column, end_line, end_column }] }`
pub fn handle_lsp_goto_definition(req: &RawRequest, ctx: &AppContext) -> Response {
    let params = match serde_json::from_value::<LspGotoDefinitionParams>(req.params.clone()) {
        Ok(params) => params,
        Err(err) => {
            return Response::error(
                &req.id,
                "invalid_request",
                format!("lsp_goto_definition: invalid params: {err}"),
            );
        }
    };

    if params.line == 0 {
        return Response::error(
            &req.id,
            "invalid_request",
            "lsp_goto_definition: 'line' must be >= 1",
        );
    }

    let file_path = match ctx.validate_read_path(&req.id, req.session(), Path::new(&params.file)) {
        Ok(path) => path,
        Err(resp) => return resp,
    };

    let server_keys = {
        let config = ctx.config();
        match crate::lsp::manager::ensure_file_open_unlocked(|| ctx.lsp(), &file_path, &config) {
            Ok(keys) => keys,
            Err(err) => {
                return Response::error(
                    &req.id,
                    "lsp_error",
                    format!("lsp_goto_definition: failed to open file: {err}"),
                );
            }
        }
    };

    if server_keys.is_empty() {
        return Response::error(
            &req.id,
            "no_server",
            "lsp_goto_definition: no LSP server available for this file",
        );
    }

    let canonical_path = match std::fs::canonicalize(&file_path) {
        Ok(path) => path,
        Err(err) => {
            return Response::error(
                &req.id,
                "lsp_error",
                format!("lsp_goto_definition: cannot canonicalize path: {err}"),
            );
        }
    };

    let position_params =
        match build_text_document_position(&canonical_path, params.line, params.character) {
            Ok(position) => position,
            Err(err) => {
                return Response::error(
                    &req.id,
                    "lsp_error",
                    format!("lsp_goto_definition: failed to build position: {err}"),
                );
            }
        };

    let goto_params = lsp_types::GotoDefinitionParams {
        text_document_position_params: position_params,
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };

    ctx.lsp().drain_events();

    let config = ctx.config();
    let Some(result) = crate::lsp::manager::send_file_request_unlocked::<GotoDefinition, _>(
        || ctx.lsp(),
        &canonical_path,
        &config,
        goto_params,
    ) else {
        return Response::error(
            &req.id,
            "no_server",
            "lsp_goto_definition: no active LSP client for file",
        );
    };

    match result {
        Ok(Some(response)) => {
            let definitions = match response {
                GotoDefinitionResponse::Scalar(location) => std::iter::once(&location)
                    .filter(|location| super::lsp_navigation::may_name(&location.uri))
                    .map(location_to_json)
                    .collect::<Vec<_>>(),
                GotoDefinitionResponse::Array(locations) => locations
                    .iter()
                    .filter(|location| super::lsp_navigation::may_name(&location.uri))
                    .map(location_to_json)
                    .collect(),
                GotoDefinitionResponse::Link(links) => links
                    .iter()
                    .filter(|link| super::lsp_navigation::may_name(&link.target_uri))
                    .map(location_link_to_json)
                    .collect(),
            };

            Response::success(&req.id, serde_json::json!({ "definitions": definitions }))
        }
        Ok(None) => Response::success(&req.id, serde_json::json!({ "definitions": [] })),
        Err(err) => Response::error(
            &req.id,
            "lsp_error",
            format!("lsp_goto_definition: request failed: {err}"),
        ),
    }
}

fn location_to_json(location: &Location) -> serde_json::Value {
    let (line, column, end_line, end_column) = lsp_range_to_aft(&location.range);
    let file = uri_to_path(&location.uri)
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| location.uri.as_str().to_string());

    serde_json::json!({
        "file": file,
        "line": line,
        "column": column,
        "end_line": end_line,
        "end_column": end_column,
    })
}

fn location_link_to_json(link: &LocationLink) -> serde_json::Value {
    let (line, column, end_line, end_column) = lsp_range_to_aft(&link.target_selection_range);
    let file = uri_to_path(&link.target_uri)
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| link.target_uri.as_str().to_string());

    serde_json::json!({
        "file": file,
        "line": line,
        "column": column,
        "end_line": end_line,
        "end_column": end_column,
    })
}
