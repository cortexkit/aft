//! Inspect list surface adapter.
//!
//! Handles list truncation envelope construction and trailer formatting for `aft_inspect`.
//!
//! List registration:
//! Every array `build_inspect_payload` emits under an independent `topK` is a registered list:
//! - `payload.details.<category>`
//! - `payload.details.<category>_test_only`
//! - `payload.details.<category>_generated`
//! - `payload.details.diagnostics` (auto-emitted or selected; macro coverage hints
//!   are counted separately before applying the page limit)
//! - `payload.details.diagnostics_uncovered_files` (auto-emitted when scoped files have no
//!   authoritative diagnostics; `payload.gaps` and `payload.summary.diagnostics.gaps`
//!   use the same page for per-file rows and `affected_files` paths)
//! - `payload.details.complexity_skipped_files` (auto-emitted under the skipped-file
//!   cap, with bounded line counts only for the displayed size-skipped paths)
//! - Summary previews `top`, `test_only_top`, and `generated_top` use
//!   `inspect::manager::scoped_top_preview` with `TOP_PREVIEW_ITEMS` only after
//!   scope filtering. They are examples, not enumerations; their sibling counts
//!   describe the full filtered lists and drill-down carries the list envelopes.
//! - The status header shows every explicitly requested cause first, then
//!   previews unrequested causes up to `MAX_INSPECT_HEADER_PARTS` total parts.
//!   Within each group, short scanner explanations precede diagnostic causes. It
//!   adds `+N more` rather than a list envelope because this is a headline;
//!   all scanner reasons remain in the body and structured gaps, and diagnostic
//!   overflow reasons are rendered in the body. This cap never changes `complete`.
//!
//! Truncation causes:
//! - `cap`: Selecting cut, per-list `topK` limiting.
//! - Total: `Total::Exact(n)` from the counted post-filter domain size (items before `topK`).
//! - Narrow: `&["topK", "scope", "sections"]`.
//! - Unit: `Unit::Items`.

use aft_base::list_envelope::{ListEnvelope, Reason, Total, Unit};
use serde_json::{Map, Value};

/// Command name associated with inspect in the surface registry.
pub const COMMAND: &str = "inspect";

/// Permitted unit word for inspect lists.
pub const UNIT: Unit = Unit::Items;

/// Narrowing parameters accepted by inspect in fixed render order.
pub const NARROW: &[&str] = &["topK", "scope", "sections"];

/// Wire key suffix for list envelopes.
pub const LIST_ENVELOPE_SUFFIX: &str = "_list_envelope";

/// Derive the wire key for an inspect list envelope beside its array in `details`.
pub fn derive_inspect_wire_key(list_key: &str) -> String {
    format!("{list_key}{LIST_ENVELOPE_SUFFIX}")
}

/// Construct the truncation envelope for an inspect list if truncated.
///
/// Returns `None` if `shown >= total`, meaning the list enumeration was complete.
pub fn build_inspect_envelope(shown: usize, total: usize) -> Option<ListEnvelope> {
    if shown >= total {
        return None;
    }

    Some(ListEnvelope::new(
        shown,
        Total::Exact(total),
        UNIT,
        vec![Reason::Cap],
        NARROW,
    ))
}

/// Attach first-page counts and pagination metadata beside the findings array.
/// Complete pages have no cap reason, so their metadata produces no text trailer.
pub fn attach_inspect_envelope(
    details: &mut Map<String, Value>,
    list_key: &str,
    shown: usize,
    total: usize,
) -> Option<ListEnvelope> {
    attach_inspect_page_envelope(details, list_key, shown, total, 0)
}

/// Always attach pagination metadata, including on exhausted and empty pages.
/// Only a page with more rows ahead is a capped enumeration.
pub fn attach_inspect_page_envelope(
    details: &mut Map<String, Value>,
    list_key: &str,
    shown: usize,
    total: usize,
    offset: usize,
) -> Option<ListEnvelope> {
    let end = offset.saturating_add(shown);
    let next_offset = (end < total && shown > 0).then_some(end);
    let envelope = ListEnvelope::new(
        shown,
        Total::Exact(total),
        UNIT,
        if end < total {
            vec![Reason::Cap]
        } else {
            vec![]
        },
        NARROW,
    );
    if let Ok(val) = serde_json::to_value(&envelope) {
        let mut val = val;
        val["offset"] = serde_json::json!(offset);
        val["next_offset"] = serde_json::json!(next_offset);
        val["reasons"] = serde_json::json!(envelope.causes);
        details.insert(derive_inspect_wire_key(list_key), val);
    }
    Some(envelope)
}

/// Render the trailer text for an inspect envelope.
///
/// Dispatches through `ndjson_text::build_ndjson_text` to reuse centralized trailer formatting
/// rather than invoking `render_trailer` directly.
pub fn render_inspect_envelope_trailer(envelope: &ListEnvelope, list_key: &str) -> Option<String> {
    let wire_key = derive_inspect_wire_key(list_key);
    let data = serde_json::json!({ wire_key: envelope });
    let text = aft_base::ndjson_text::build_ndjson_text(
        "",
        &data,
        Some(&format!("payload.details.{list_key}")),
        false,
    );
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Render the trailer text for an optional inspect envelope value.
pub fn trailer_for_envelope(envelope_val: Option<&Value>, list_key: &str) -> Option<String> {
    let val = envelope_val?;
    let envelope: ListEnvelope = serde_json::from_value(val.clone()).ok()?;
    render_inspect_envelope_trailer(&envelope, list_key)
}

/// Render the trailer text for a list key from the `details` map if its envelope is present.
pub fn trailer_from_details(details: &Map<String, Value>, list_key: &str) -> Option<String> {
    let wire_key = derive_inspect_wire_key(list_key);
    trailer_for_envelope(details.get(&wire_key), list_key)
}
