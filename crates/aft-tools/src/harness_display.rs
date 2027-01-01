//! Read-only projection of a native reply into a harness's drawing data.
//!
//! The budget applies to serialized JSON, including repeated patch strings.
//! Shorten the longest diffs first at a line end, then the longest free-form
//! text. Break equal-length ties by sorted object key and then array order.
//! Preserve paths and structured fields; if the object still will not fit,
//! omit the sidecar rather than changing the tool result.

mod opencode;
mod opencode_diff;
mod pi;
mod pi_diff;
mod structured;
#[cfg(test)]
mod tests;

use serde_json::{json, Map, Value};
pub use structured::project_structured;

fn select_document_details(reply: &Value, details: &mut Map<String, Value>) {
    select(
        reply,
        &[
            ("document_notes", "document_notes"),
            ("document_edit_notes", "document_edit_notes"),
            ("document_places", "document_places"),
            ("document_places_truncated", "document_places_truncated"),
        ],
        details,
    );
}

pub use aft_base::protocol::HARNESS_DISPLAY_META_KEY as KEY;
pub const CAPABILITY: &str = "harness-display/v1";
const MAX_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Harness {
    OpenCode,
    Pi,
}

impl Harness {
    pub fn from_bind(harness: &str, capabilities: Option<&[String]>) -> Option<Self> {
        if !capabilities?.iter().any(|c| c == CAPABILITY) {
            return None;
        }
        match harness {
            "opencode" | "opencode2" => Some(Self::OpenCode),
            "pi" => Some(Self::Pi),
            _ => None,
        }
    }
}

pub fn supports(harness: Harness, tool: &str) -> bool {
    match (harness, tool) {
        (
            Harness::OpenCode,
            "bash" | "powershell" | "read" | "edit" | "write" | "apply_patch" | "patch" | "grep"
            | "glob" | "zoom" | "aft_zoom",
        ) => true,
        (
            Harness::Pi,
            "bash" | "powershell" | "read" | "edit" | "write" | "search" | "aft_search",
        ) => true,
        (Harness::Pi, tool) => pi::passes_details(tool),
        _ => false,
    }
}

pub fn project(
    harness: Harness,
    tool: &str,
    args: &Value,
    reply: &Value,
    root: &str,
) -> Option<Value> {
    if reply["success"] == false {
        // The plugins throw on these native failures. No result card follows.
        return None;
    }
    let display = match harness {
        Harness::OpenCode => json!({"metadata": opencode::project(tool, args, reply, root)?}),
        Harness::Pi => json!({"details": pi::project(tool, args, reply)?}),
    };
    let has_truncated = matches!(
        (harness, tool),
        (Harness::OpenCode, "bash" | "powershell" | "grep" | "glob")
            | (
                Harness::Pi,
                "bash" | "powershell" | "edit" | "write" | "grep"
            )
    );
    let bounded = bound(display, has_truncated);
    if bounded.is_none() {
        tracing::debug!(
            tool,
            "a tool call's display data is left out: it is too large"
        );
    }
    bounded
}

fn select(source: &Value, fields: &[(&str, &str)], target: &mut Map<String, Value>) {
    for (from, to) in fields {
        if let Some(value) = source.get(from) {
            target.insert((*to).into(), value.clone());
        }
    }
}

fn hashline(args: &Value, reply: &Value) -> bool {
    args["patch"].is_string()
        || (reply.get("diff").is_none() && reply.get("classifications").is_some())
}

fn live_task(reply: &Value) -> bool {
    reply["task_id"].as_str().is_some_and(|id| !id.is_empty())
        && reply["status"].as_str().is_some_and(|status| {
            !matches!(
                status,
                "completed" | "failed" | "timed_out" | "killed" | "fate_unknown"
            )
        })
}

fn bound(mut value: Value, has_truncated: bool) -> Option<Value> {
    if serde_json::to_vec(&value).ok()?.len() <= MAX_BYTES {
        return Some(value);
    }
    for diff in [true, false] {
        while let Some(text) = longest(&mut value, "", diff) {
            let prefix = text.floor_char_boundary(text.len() / 2);
            let end = if diff {
                text[..prefix].rfind('\n').map_or(0, |p| p + 1)
            } else {
                prefix
            };
            text.truncate(end);
            for envelope in ["metadata", "details"] {
                if let Some(fields) = value.get_mut(envelope).and_then(Value::as_object_mut) {
                    if has_truncated || fields.contains_key("truncated") {
                        fields.insert("truncated".into(), Value::Bool(true));
                    }
                }
            }
            if serde_json::to_vec(&value).ok()?.len() <= MAX_BYTES {
                return Some(value);
            }
        }
    }
    None
}

fn longest<'a>(value: &'a mut Value, key: &str, diff: bool) -> Option<&'a mut String> {
    match value {
        Value::Object(object) => {
            // serde_json can use either insertion order or a sorted map.
            let mut candidates: Vec<_> = object.iter_mut().collect();
            candidates.sort_unstable_by(|a, b| a.0.cmp(b.0));
            candidates
                .into_iter()
                .filter_map(|(k, v)| longest(v, k, diff))
                .max_by_key(|s| s.len())
        }
        Value::Array(values) => values
            .iter_mut()
            .filter_map(|v| longest(v, key, diff))
            .max_by_key(|s| s.len()),
        Value::String(s)
            if (diff && matches!(key, "diff" | "patch"))
                || (!diff
                    && matches!(
                        key,
                        "text"
                            | "output"
                            | "preview"
                            | "content"
                            | "data"
                            | "message"
                            | "description"
                            | "output_preview"
                            | "running_output_preview"
                            | "pty_raw"
                            | "pty_screen"
                            | "partialSummary"
                    )) =>
        {
            (!s.is_empty()).then_some(s)
        }
        _ => None,
    }
}
