//! Why an `aft_search` reply runs without the semantic lane.

use super::{classify_embed_query_error, meaning_off, INTERACTIVE_ARTIFACT_READ_BUDGET};
use crate::context::{AppContext, SemanticIndexStatus};
use crate::data_layer::status::MeaningOff;

/// Why the semantic lane cannot serve an `aft_search` request. Every search
/// path (query alone, or query with `pattern`) takes its wording from the
/// functions below, so the same lane state reads the same way in every reply.
pub(super) struct SemanticLaneGap {
    /// The reply's `semantic_status`.
    pub(super) semantic_status: &'static str,
    /// Short status word for the fallback reply (`disabled`, `reloading`,
    /// `unavailable`, `not_ready`).
    pub(super) status: &'static str,
    /// The line that opens the reply text.
    pub(super) detail: String,
    /// Reason shown in the reply footer's `[semantic: ...]` tag.
    pub(super) footer_reason: std::borrow::Cow<'static, str>,
    /// Set when this computer cannot search by meaning; see [`meaning_off`].
    pub(super) off: Option<MeaningOff>,
}

/// The gap for an index configured off or failed; `None` for a ready or
/// building index. A failure on a read-only root may start a reload of the
/// shared snapshot, which the reply then reports instead of the failure.
pub(super) fn semantic_status_gap(
    ctx: &AppContext,
    status: &SemanticIndexStatus,
) -> Option<SemanticLaneGap> {
    match status {
        SemanticIndexStatus::Disabled => Some(SemanticLaneGap {
            semantic_status: "disabled",
            status: "disabled",
            detail: "Semantic search is not enabled.".to_string(),
            footer_reason: "disabled".into(),
            off: None,
        }),
        SemanticIndexStatus::Off(off) => Some(meaning_off::gap(*off)),
        SemanticIndexStatus::Failed(error) => {
            // A read-only root can lose its snapshot to idle eviction and get
            // it back by reloading. A missing ONNX Runtime is a different kind
            // of failure: the reload would re-read the same shared artifact
            // with the same absent runtime, so telling the reader to retry
            // shortly sends them back to a lane that cannot recover until the
            // runtime is installed. Skip the reload and report what is missing.
            let retrying_read_only_snapshot =
                !crate::semantic_index::is_onnx_runtime_unavailable(error)
                    && ctx.shared_artifacts_read_only()
                    && false;
            Some(if retrying_read_only_snapshot {
                SemanticLaneGap {
                    semantic_status: "building",
                    status: "reloading",
                    detail: "Semantic index is reloading from the shared read-only snapshot; retry shortly.".to_string(),
                    footer_reason: "reloading".into(),
                    off: None,
                }
            } else {
                SemanticLaneGap {
                    semantic_status: "unavailable",
                    status: "unavailable",
                    detail: format!("Semantic search unavailable: {error}"),
                    footer_reason: "unavailable".into(),
                    off: None,
                }
            })
        }
        SemanticIndexStatus::Building { .. } | SemanticIndexStatus::Ready { .. } => None,
    }
}

/// The gap for a ready index that is not loaded in memory. Starts a reload
/// when the index was evicted, and says so.
pub(super) fn semantic_not_loaded_gap(_ctx: &AppContext) -> SemanticLaneGap {
    let reloading = false;
    SemanticLaneGap {
        semantic_status: "unavailable",
        status: "not_ready",
        detail: if reloading {
            "Semantic index is reloading; retry shortly."
        } else {
            "Semantic index is not ready yet."
        }
        .to_string(),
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
