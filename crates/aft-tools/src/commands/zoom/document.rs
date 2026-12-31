use std::path::Path;

use serde_json::json;

use super::{
    capture, is_http_url, parse_zoom_symbol_names, serialize_zoom_target_response, LangId,
};
use crate::commands::document::{self, Outcome};
use crate::protocol::{RawRequest, Response};

pub(super) fn one(
    req: &RawRequest,
    file: &str,
    path: &Path,
    outcome: &Outcome,
    selector: &str,
) -> Response {
    let text = match outcome.clone().into_text(&req.id, "zoom") {
        Ok(text) => text,
        Err(response) => return response,
    };
    let mut response = document::zoom(&req.id, &text, path, selector);
    if response.success && is_http_url(file) {
        response.data["content_files"] = json!([]);
    }
    response
}

pub(super) fn target(
    req: &RawRequest,
    file: &str,
    path: &Path,
    outcome: Outcome,
    start: Option<usize>,
    end: Option<usize>,
) -> Response {
    // Document selectors, like Markdown headings, can contain whitespace and commas.
    let selectors = match parse_zoom_symbol_names(&req.params, Some(LangId::Markdown)) {
        Ok(selectors) => selectors,
        Err(refusal) => return refusal,
    };
    if start.is_some() || end.is_some() {
        let (Some(start), Some(end)) = (start, end) else {
            return Response::error(
                &req.id,
                "invalid_request",
                "Provide both start_line and end_line for line-range mode.",
            );
        };
        if start == 0 || end < start || !selectors.is_empty() {
            return Response::error(
                &req.id,
                "invalid_request",
                "Provide either symbols or an ascending 1-based line range, not both.",
            );
        }
        let doc = match outcome.into_text(&req.id, "zoom") {
            Ok(doc) => doc,
            Err(response) => return response,
        };
        let end = end.min(doc.text.lines().count());
        if start > end {
            return Response::error(
                &req.id,
                "invalid_range",
                "The start line is past the end of the document.",
            );
        }
        let mut response = document::zoom_lines(&req.id, &doc, path, "", start, end);
        if is_http_url(file) {
            response.data["content_files"] = json!([]);
        }
        return response;
    }
    capture::parsed(file, &selectors);
    crate::run_tool_call::read_trace::note_symbols(selectors.len());
    match selectors.as_slice() {
        [] => Response::error(
            &req.id,
            "invalid_request",
            "Provide a document heading, part or cell range in symbols.",
        ),
        [selector] => one(req, file, path, &outcome, selector),
        _ => {
            let mut complete = true;
            let symbols: Vec<_> = selectors
                .iter()
                .map(|name| {
                    let response = one(req, file, path, &outcome, name);
                    complete &= response.success && response.data["complete"] != false;
                    json!({"name":name,"response":serialize_zoom_target_response(req, response)})
                })
                .collect();
            Response::success(&req.id, json!({"symbols":symbols,"complete":complete}))
        }
    }
}
