//! Route-negotiated tool results and producer budgets. Tool arguments cannot opt in.

pub(crate) use crate::protocol::RESULT_FORMAT;
// Catalog declarations advertise support; replies follow each route's negotiated
// capability. Routes that do not request RESULT_FORMAT keep their legacy bodies.
pub(super) const DECLARE_RESULT_FORMAT: bool = true;
pub(crate) use crate::response_finalize::{too_large, MAX_RESULT_BYTES};
pub(crate) const FALLBACK_ERROR_CODE: &str = "tool_error";

pub(super) fn oversized_match_action(data: &serde_json::Value) -> Option<String> {
    let rows = if data["rendered_matches"].is_number() {
        data["matches"].as_array()?
    } else if data["semantic_status"].is_string() {
        data["results"].as_array()?
    } else {
        return None;
    };
    oversized_match_rows_action(rows)
}

pub(super) fn oversized_match_rows_action(rows: &[serde_json::Value]) -> Option<String> {
    let (_, file, line) = rows
        .iter()
        .flat_map(|row| {
            let lines = row["lines"]
                .as_array()
                .map_or_else(|| std::slice::from_ref(row), Vec::as_slice);
            lines.iter().map(move |line| (row, line))
        })
        .filter_map(|(row, record)| {
            let file = row["file"].as_str()?;
            let line = record["line"]
                .as_u64()
                .or_else(|| record["start_line"].as_u64())?;
            Some((serde_json::to_vec(record).ok()?.len(), file, line))
        })
        .max_by_key(|(bytes, _, _)| *bytes)?;
    let read = crate::tool_gate::reply_hint("read", ", or use read at that line");
    Some(format!("largest match record: {file}:{line}. Narrow the call with paths, pattern, or offset/limit{read}."))
}

pub(super) fn accepts(capabilities: Option<&[String]>) -> bool {
    capabilities.is_some_and(|items| items.iter().any(|item| item == RESULT_FORMAT))
}

/// The source document size for a PDF attachment, before base64 and envelope overhead.
pub(super) fn pdf_attachment_size(data: &serde_json::Value) -> Option<usize> {
    data.get("attachments")?
        .as_array()?
        .iter()
        .find_map(|part| {
            let is_pdf = part["kind"] == "pdf" || part["mime"] == "application/pdf";
            is_pdf
                .then(|| part["bytes"].as_u64())
                .flatten()
                .and_then(|bytes| usize::try_from(bytes).ok())
        })
}

pub(super) fn too_large_for_data(
    id: &str,
    body_size: usize,
    data: &serde_json::Value,
    action: &str,
) -> crate::protocol::Response {
    if let Some(byte_size) = pdf_attachment_size(data) {
        aft_tools::response_finalize::pdf_too_large(id, byte_size)
    } else {
        too_large(id, body_size, action)
    }
}

#[cfg(test)]
pub(crate) use aft_net::secret::call_context::active;
pub(crate) use aft_net::secret::call_context::enter;

pub(super) fn error_code(code: Option<&str>) -> String {
    let mut normalized = String::new();
    for byte in code.unwrap_or("").bytes() {
        if byte.is_ascii_alphanumeric() {
            normalized.push(byte.to_ascii_lowercase() as char);
        } else if !normalized.is_empty() && !normalized.ends_with('_') {
            normalized.push('_');
        }
    }
    let normalized = normalized.trim_end_matches('_');
    if normalized.is_empty() {
        FALLBACK_ERROR_CODE.into()
    } else if normalized.as_bytes()[0].is_ascii_digit() {
        format!("error_{normalized}")
    } else {
        normalized.into()
    }
}
