//! The line that says how many paths the read policy kept out of a reply.

use serde_json::Value;

/// Say how many paths the read policy kept out of a reply whose command
/// didn't say so in its own text.
pub(super) fn with_denied_note(text: String, data: &Value) -> String {
    let Some(count) = data["skipped_denied"].as_u64().filter(|count| *count > 0) else {
        return text;
    };
    let note = crate::context::confinement::denied_note(count as usize);
    if text.contains(&note) {
        return text;
    }
    if text.is_empty() {
        return note;
    }
    // Keep a list's "shown N of M" line last.
    match text.rsplit_once('\n') {
        Some((body, trailer)) if trailer.starts_with("shown ") => {
            format!("{}\n\n{note}\n{trailer}", body.trim_end_matches('\n'))
        }
        _ => format!("{}\n\n{note}", text.trim_end_matches('\n')),
    }
}

pub(super) fn prepend_callgraph_skipped_denied(text: String, data: &Value) -> String {
    let Some(count) = data["skipped_denied"].as_u64().filter(|count| *count > 0) else {
        return text;
    };
    let summary = super::skipped_file_summary(count);
    if text.is_empty() {
        summary
    } else {
        // Keep a list's "shown N of M" line last.
        format!("{summary}\n\n{text}")
    }
}
