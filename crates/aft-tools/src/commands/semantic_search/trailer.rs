use std::fmt;

use crate::list_envelope::{ListEnvelope, Reason, Total, Unit};

use super::paging::{SearchPage, StopState};
use super::{SemanticIndexStatus, SemanticLaneDisclosure, SemanticLaneState};
use aft_base::semantic_status::{BATTERY_PAUSE_LINE, BATTERY_PAUSE_STATE};

pub(super) fn semantic_status_label(status: &SemanticIndexStatus) -> &'static str {
    match status {
        SemanticIndexStatus::Ready { .. } => "ready",
        SemanticIndexStatus::Building { stage, .. } if stage == BATTERY_PAUSE_STATE => {
            BATTERY_PAUSE_STATE
        }
        SemanticIndexStatus::Building { .. } => "building",
        SemanticIndexStatus::Disabled => "disabled",
        SemanticIndexStatus::Off(_) => super::meaning_off::STATUS,
        // A failed index needs a repair; no word should imply an attempt is under way.
        SemanticIndexStatus::Failed(_) => "unavailable",
    }
}

pub(super) fn battery_paused_lane() -> SemanticLaneState {
    SemanticLaneState {
        semantic_status: BATTERY_PAUSE_STATE,
        backend_unavailable: None,
        disclosure: Some(SemanticLaneDisclosure {
            text: BATTERY_PAUSE_LINE.into(),
            note: BATTERY_PAUSE_LINE.into(),
        }),
    }
}

pub(super) fn semantic_progress_label(
    status: Option<&SemanticIndexStatus>,
    lane: &crate::feature_status::IndexObservation,
) -> Option<String> {
    use crate::feature_status::IndexEffective;
    match status? {
        SemanticIndexStatus::Ready { refreshing, .. }
            if !refreshing.is_empty() && lane.is_ready() && !lane.disk_paused() =>
        {
            Some("refreshing (previous generation serving)".into())
        }
        SemanticIndexStatus::Building {
            stage,
            entries_done,
            entries_total,
            ..
        } if lane.effective == IndexEffective::Building => {
            match (stage.as_str(), entries_done, entries_total) {
                (BATTERY_PAUSE_STATE, _, _) => Some(BATTERY_PAUSE_LINE.into()),
                ("waiting_for_onnx_runtime_download", _, _) => {
                    Some("waiting for ONNX Runtime download".into())
                }
                (_, Some(done), Some(total)) if *total > 0 => {
                    Some(format!("building {}%", done.saturating_mul(100) / total))
                }
                ("loading_artifacts", _, _) => Some("loading".into()),
                _ => None,
            }
        }
        _ => None,
    }
}

pub(super) fn append_lane_labels(text: &str, labels: &[String]) -> String {
    if !text.contains(BATTERY_PAUSE_LINE) {
        return format!("{text}\n{}", labels.join("\n"));
    }
    let mut result = text.to_string();
    for label in labels {
        if label.ends_with(BATTERY_PAUSE_LINE) {
            continue;
        }
        result.push('\n');
        result.push_str(label);
    }
    result
}

#[cfg(test)]
mod battery_tests {
    use super::*;

    #[test]
    fn on_battery_search_discloses_the_pause_without_calling_the_backend_unavailable() {
        let snapshot = SemanticIndexStatus::Building {
            stage: BATTERY_PAUSE_STATE.into(),
            files: None,
            entries_done: None,
            entries_total: None,
        };
        assert_eq!(semantic_status_label(&snapshot), BATTERY_PAUSE_STATE);
        let lane = battery_paused_lane();
        assert_eq!(
            lane.opening_line().as_deref(),
            Some("The semantic index will continue when the computer is plugged in.")
        );
        assert!(lane.backend_unavailable.is_none());
        let building = crate::feature_status::IndexObservation::building();
        let progress = semantic_progress_label(Some(&snapshot), &building).unwrap();
        assert_eq!(progress, BATTERY_PAUSE_LINE);
        let text = append_lane_labels(BATTERY_PAUSE_LINE, &[format!("semantic: {progress}")]);
        assert_eq!(text, BATTERY_PAUSE_LINE);
        let normal = SemanticIndexStatus::Building {
            stage: "filling".into(),
            files: None,
            entries_done: None,
            entries_total: None,
        };
        assert_eq!(semantic_status_label(&normal), "building");
    }
}

pub(super) fn observe_trigram(
    ctx: &crate::context::AppContext,
    ready: bool,
) -> crate::feature_status::IndexObservation {
    use crate::feature_status::{observed_index_status, IndexObservation, IndexPlane};
    let observed = observed_index_status(ctx, ctx, IndexPlane::Trigram);
    if observed.disk_paused() {
        return observed;
    }
    if ready {
        IndexObservation::ready()
    } else if observed.is_ready() {
        // The persisted index was usable but did not load in time to answer.
        IndexObservation::building()
    } else {
        observed
    }
}

pub(super) fn fallback_search_envelope(
    shown: usize,
    more_available: bool,
    engine_capped: bool,
    walk_limited: bool,
) -> Option<ListEnvelope> {
    crate::list_surfaces::search::build_fallback_search_envelope(
        shown,
        walk_limited,
        more_available,
        engine_capped,
    )
}

/// Records `pattern_coverage_complete` on a split search whose pattern read
/// and checked every candidate file. `project_index` is false for a corpus
/// outside the project, which the project's text index does not serve.
pub(super) fn certify_pattern_coverage(
    ctx: &crate::context::AppContext,
    coverage_complete: bool,
    project_index: bool,
    extras: &mut serde_json::Map<String, serde_json::Value>,
) {
    use crate::feature_status::{observed_index_status, IndexPlane};
    // A text index paused for lack of disk space keeps serving an older
    // publication that can miss files changed since, so its candidates are
    // not proof that every matching file was checked.
    let paused =
        project_index && observed_index_status(ctx, ctx, IndexPlane::Trigram).disk_paused();
    if coverage_complete && !paused {
        extras.insert(
            "pattern_coverage_complete".into(),
            serde_json::Value::Bool(true),
        );
    }
}

/// Drops the pattern coverage claim when the text-index label reports a disk
/// pause: the paused index may serve an older publication, and the footer must
/// not certify coverage beside a label saying so.
pub(super) fn withhold_paused_coverage(
    data: &mut serde_json::Map<String, serde_json::Value>,
    trigram: &crate::feature_status::IndexObservation,
) {
    if trigram.disk_paused() {
        data.remove("pattern_coverage_complete");
    }
}

pub(super) fn semantic_not_observed(worker: bool) -> &'static str {
    if worker {
        "semantic: unavailable (meaning search runs only for projects a main agent has open)"
    } else if aft_base::tool_gate::reply_tool_available("grep") {
        "semantic: no index ready or building for this project; open it in a main session or use grep"
    } else {
        "semantic: no index ready or building for this project; open it in a main session"
    }
}

/// Explain why the backend cannot answer in the `semantic:` status line.
pub(super) fn paused_backend_detail(
    backend: &crate::context::EmbeddingBackendHealthSnapshot,
) -> String {
    use crate::synapse_embed::PauseCause;
    let cause = backend.pause_cause.unwrap_or(PauseCause::Transient);
    if cause == PauseCause::WarmingUp {
        let now = crate::semantic_index::unix_millis_now();
        super::warming_up_embedding_detail(
            backend
                .paused_until_ms
                .filter(|until| *until > now)
                .map(|until| until - now),
        )
    } else {
        super::embed_refusal::fallback_detail(cause).into()
    }
}

pub const SEARCH_NARROW_FIELDS: &[&str] = &["offset", "topK", "path", "includeTests"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchTotal {
    Exact(usize),
    AtLeast(usize),
}

impl SearchTotal {
    fn shared_total(self) -> Total {
        match self {
            Self::Exact(value) => Total::Exact(value),
            Self::AtLeast(value) => Total::AtLeast(value),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExactPassState<'a> {
    Complete,
    Bounded {
        files: usize,
        reason: &'a str,
        disclosure_lines: &'a [&'a str],
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingBoundedExactPassDisclosure {
    expected_line: String,
}

impl fmt::Display for MissingBoundedExactPassDisclosure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "an exhausted exact pass must include `{}` in the same reply",
            self.expected_line
        )
    }
}

impl std::error::Error for MissingBoundedExactPassDisclosure {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchTrailer {
    pub shown: usize,
    pub total: SearchTotal,
    pub stop_state: StopState,
}

impl SearchTrailer {
    pub fn from_page(
        page: &SearchPage,
        exact_pass: ExactPassState<'_>,
    ) -> Result<Self, MissingBoundedExactPassDisclosure> {
        if page.stop_state == StopState::S2Exhausted {
            if let ExactPassState::Bounded {
                files,
                reason,
                disclosure_lines,
            } = exact_pass
            {
                let expected_line = format!("exact pass: bounded ({files} files, {reason})");
                if !disclosure_lines
                    .iter()
                    .any(|line| line.starts_with(&expected_line))
                {
                    return Err(MissingBoundedExactPassDisclosure { expected_line });
                }
            }
        }

        let total = match page.stop_state {
            StopState::S2Exhausted => SearchTotal::Exact(page.total_at_stop()),
            StopState::S1MoreAtDepth | StopState::S3DepthCap => {
                SearchTotal::AtLeast(page.total_at_stop())
            }
        };
        Ok(Self {
            shown: page.shown(),
            total,
            stop_state: page.stop_state,
        })
    }

    /// Projects the engine stop state into the shared list-envelope grammar.
    ///
    /// An exhausted ranked list has an exact total; if the requested page omits
    /// results, the page limit is the selecting cause. A filesystem walk is a
    /// separate bounded-input path and reports `walk` where that walk is known
    /// to have limited coverage.
    pub fn shared_envelope_projection(&self) -> ListEnvelope {
        let complete = self.stop_state == StopState::S2Exhausted
            && self.total == SearchTotal::Exact(self.shown);
        let causes = if complete {
            Vec::new()
        } else {
            vec![match self.stop_state {
                StopState::S1MoreAtDepth => Reason::Cap,
                StopState::S2Exhausted => Reason::Cap,
                StopState::S3DepthCap => Reason::Depth,
            }]
        };
        ListEnvelope::new(
            self.shown,
            self.total.shared_total(),
            if causes == [Reason::Cap] {
                Unit::RankedResults
            } else {
                Unit::Results
            },
            causes,
            SEARCH_NARROW_FIELDS,
        )
    }

    /// Projection for a list built partly from an input whose examination
    /// stopped at a file or time bound (a split request's pattern). Files
    /// the examination never read are neither ranked nor counted, so the
    /// total is a lower bound and the cut is attributed to the budget even
    /// when the page holds the whole list.
    pub fn bounded_input_projection(&self) -> ListEnvelope {
        let mut causes = vec![Reason::Budget];
        match self.stop_state {
            StopState::S2Exhausted => {}
            StopState::S1MoreAtDepth => causes.push(Reason::Cap),
            StopState::S3DepthCap => causes.push(Reason::Depth),
        }
        let total = match self.total {
            SearchTotal::Exact(value) | SearchTotal::AtLeast(value) => Total::AtLeast(value),
        };
        ListEnvelope::new(
            self.shown,
            total,
            Unit::Results,
            causes,
            SEARCH_NARROW_FIELDS,
        )
    }
}
