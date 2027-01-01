use std::path::Path;

use serde_json::json;

use super::{
    capture, is_http_url, parse_zoom_symbol_names, serialize_zoom_target_response, LangId,
};
use crate::commands::document::{self, scans, Outcome};
use crate::protocol::{RawRequest, Response};

pub(super) fn one(
    req: &RawRequest,
    file: &str,
    path: &Path,
    outcome: &Outcome,
    selector: &str,
    notice: &scans::Notice,
) -> Response {
    let text = match outcome.clone().into_text(&req.id, "zoom") {
        Ok(text) => text,
        Err(response) => return response,
    };
    let mut response = document::zoom(&req.id, &text, path, selector);
    if response.success {
        notice.append(&mut response.data, "document_notice", &text);
    }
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
    notice: &scans::Notice,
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
        let total = doc.text.lines().count();
        if start > total {
            return Response::error(
                &req.id,
                "invalid_range",
                "The start line is past the end of the document.",
            );
        }
        let (start, end) = notice.range(start, end);
        let mut response = document::zoom_lines(&req.id, &doc, path, "", start, end.min(total));
        notice.append(&mut response.data, "document_notice", &doc);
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
        [selector] => one(req, file, path, &outcome, selector, notice),
        _ => {
            let mut complete = true;
            let symbols: Vec<_> = selectors
                .iter()
                .map(|name| {
                    let response = one(req, file, path, &outcome, name, notice);
                    complete &= response.success && response.data["complete"] != false;
                    json!({"name":name,"response":serialize_zoom_target_response(req, response)})
                })
                .collect();
            Response::success(&req.id, json!({"symbols":symbols,"complete":complete}))
        }
    }
}

pub(super) fn selected_pages(
    params: &serde_json::Value,
    text: &aft_documents::DocumentText,
) -> Vec<u32> {
    let Ok(selectors) = parse_zoom_symbol_names(params, Some(LangId::Markdown)) else {
        return Vec::new();
    };
    let line = |key| {
        params
            .get(key)
            .and_then(serde_json::Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
    };
    let ranges = match (line("start_line"), line("end_line")) {
        (Some(start), Some(end)) if selectors.is_empty() && start > 0 && start <= end => {
            vec![(start, end)]
        }
        (None, None) => {
            let total = text.text.lines().count();
            selectors
                .iter()
                .filter_map(|selector| {
                    document::zoom_range(text, selector, total).map(|(_, start, end)| (start, end))
                })
                .collect()
        }
        _ => return Vec::new(),
    };
    text.scan_open_candidates()
        .filter(|page| {
            ranges.iter().any(|&(first, last)| {
                page.first_line as usize <= last && page.last_line as usize >= first
            })
        })
        .map(|page| page.number)
        .collect()
}

pub(super) fn warn_once(value: &mut serde_json::Value) -> bool {
    if value.get("kind").and_then(serde_json::Value::as_str) == Some("document")
        && value.get("source").and_then(serde_json::Value::as_str) == Some("scan")
    {
        value["document_scan_warning"] = json!(aft_documents::SCAN_TEXT_WARNING);
        return true;
    }
    match value {
        serde_json::Value::Array(items) => items.iter_mut().any(warn_once),
        serde_json::Value::Object(fields) => fields.values_mut().any(warn_once),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aft_documents::{Format, GapKind, Locator, PartKind, TextBuilder};

    #[test]
    fn document_scan_zoom_selects_only_pages_in_the_requested_parts() {
        let mut builder = TextBuilder::new(1_000);
        for number in 1..=4 {
            let label = format!("page {number}");
            builder.begin(PartKind::Page, &label, None, 1, Locator::Page { number });
            if number != 3 {
                builder.gap(GapKind::PageWithoutText, Some(label), 1);
            } else {
                builder.line("Native letters");
            }
        }
        let pdf = builder.finish(Format::Pdf, None);
        assert_eq!(
            selected_pages(&json!({"symbols":["pages 2-4"]}), &pdf),
            [2, 4]
        );
        assert_eq!(
            selected_pages(&json!({"start_line":1,"end_line":1}), &pdf),
            [1]
        );
        assert!(selected_pages(&json!({"symbols":["page 3"]}), &pdf).is_empty());
        assert!(selected_pages(
            &json!({"symbols":["page 2"],"start_line":1,"end_line":4}),
            &pdf
        )
        .is_empty());
    }

    #[test]
    fn document_scan_zoom_warns_only_once_in_a_batch() {
        let target = json!({"kind":"document","source":"scan","content":"An ordinary OCR line"});
        let mut answer = json!({"targets":[{"response":target.clone()},{"response":target}]});
        assert!(warn_once(&mut answer));
        assert_eq!(
            answer
                .to_string()
                .matches(aft_documents::SCAN_TEXT_WARNING)
                .count(),
            1
        );
        assert_eq!(
            answer["targets"][0]["response"]["document_scan_warning"],
            aft_documents::SCAN_TEXT_WARNING
        );
    }
}
