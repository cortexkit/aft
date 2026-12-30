//! Why an `aft_search` reply runs without the semantic lane.

use super::{classify_embed_query_error, meaning_off, INTERACTIVE_ARTIFACT_READ_BUDGET};
use crate::context::SemanticIndexStatus;
use crate::data_layer::status::MeaningOff;

/// Why the semantic lane cannot serve an `aft_search` request. Every search
/// path (query alone, or query with `pattern`) takes its wording from the
/// functions below, so the same lane state reads the same way in every reply.
pub(super) struct SemanticLaneGap {
    /// The reply's `semantic_status`.
    pub(super) semantic_status: &'static str,
    /// Short status word for the fallback reply (`disabled`, `unavailable`,
    /// `not_ready`).
    pub(super) status: &'static str,
    /// The line that opens the reply text.
    pub(super) detail: String,
    /// Reason shown in the reply footer's `[semantic: ...]` tag.
    pub(super) footer_reason: std::borrow::Cow<'static, str>,
    /// Set when this computer cannot search by meaning; see [`meaning_off`].
    pub(super) off: Option<MeaningOff>,
}

/// The gap for an index configured off or failed; `None` for a ready or
/// building index.
pub(super) fn semantic_status_gap(status: &SemanticIndexStatus) -> Option<SemanticLaneGap> {
    match status {
        SemanticIndexStatus::Disabled => Some(SemanticLaneGap {
            semantic_status: "disabled",
            status: "disabled",
            detail: "Semantic search is not enabled.".to_string(),
            footer_reason: "disabled".into(),
            off: None,
        }),
        SemanticIndexStatus::Off(off) => Some(meaning_off::gap(*off)),
        SemanticIndexStatus::Failed(error) => Some(SemanticLaneGap {
            semantic_status: "unavailable",
            status: "unavailable",
            detail: format!("Semantic search unavailable: {error}"),
            footer_reason: "unavailable".into(),
            off: None,
        }),
        SemanticIndexStatus::Building { .. } | SemanticIndexStatus::Ready { .. } => None,
    }
}

/// The gap for a ready index that is not loaded in memory.
pub(super) fn semantic_not_loaded_gap() -> SemanticLaneGap {
    SemanticLaneGap {
        semantic_status: "unavailable",
        status: "not_ready",
        detail: "Semantic index is not ready yet.".to_string(),
        footer_reason: "not_ready".into(),
        off: None,
    }
}

/// The gap for a query embedding that failed or timed out.
pub(super) fn semantic_embed_gap(error: &str) -> SemanticLaneGap {
    if let Some(off) = MeaningOff::from_text(error) {
        return meaning_off::gap(off);
    }
    let classified = classify_embed_query_error(error);
    SemanticLaneGap {
        semantic_status: "unavailable",
        status: "unavailable",
        detail: classified.detail,
        footer_reason: classified.footer_reason,
        off: None,
    }
}

/// The gap for semantic artifacts that stayed locked past the interactive
/// read budget.
pub(super) fn semantic_artifacts_busy_gap() -> SemanticLaneGap {
    SemanticLaneGap {
        semantic_status: "unavailable",
        status: "unavailable",
        detail: format!(
            "Semantic search artifacts remained busy beyond {}ms.",
            INTERACTIVE_ARTIFACT_READ_BUDGET.as_millis()
        ),
        footer_reason: "artifact contention".into(),
        off: None,
    }
}
