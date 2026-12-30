//! How a search reply reads on a computer that cannot search by meaning:
//! one line once in a conversation, and `[semantic: off]` at the end of every
//! result. Nothing is broken then, so no reply calls the search unavailable.

use serde_json::{json, Map, Value};

use super::lane_gap::SemanticLaneGap;
use crate::data_layer::status::{MeaningOff, SemanticIndexStatus};
use crate::feature_status::IndexObservation;

/// The reply's `semantic_status`, and the word in its closing tag.
pub(super) const STATUS: &str = "off";

/// The closing tag, in place of the `semantic: ...` lane label.
const TAG: &str = "[semantic: off]";

/// Reply field that carries the machine-readable cause ([`MeaningOff::code`]).
pub(super) const CODE_KEY: &str = "semantic_off";

/// The gap of a lane that is off. Its empty detail keeps the reply from
/// opening with a sentence about it.
pub(super) fn gap(off: MeaningOff) -> SemanticLaneGap {
    SemanticLaneGap {
        semantic_status: STATUS,
        status: STATUS,
        detail: String::new(),
        footer_reason: STATUS.into(),
        off: Some(off),
    }
}

pub(super) fn from_status(status: &SemanticIndexStatus) -> Option<MeaningOff> {
    match status {
        SemanticIndexStatus::Off(off) => Some(*off),
        _ => None,
    }
}

/// Records on a reply that its own query found the lane off, which the index
/// observed afterwards may not say yet.
pub(super) fn record(data: &mut Map<String, Value>, off: Option<MeaningOff>) {
    if let Some(off) = off {
        data.insert(CODE_KEY.to_string(), json!(off.code()));
    }
}

/// Why the lane is off for this reply: what its query found, or what the
/// index reports.
pub(super) fn of_reply(data: &Map<String, Value>, lane: &IndexObservation) -> Option<MeaningOff> {
    data.get(CODE_KEY)
        .and_then(Value::as_str)
        .and_then(|code| MeaningOff::ALL.into_iter().find(|off| off.code() == code))
        .or_else(|| lane.meaning_off_reason())
}

/// Ends the reply with `labels` and the closing tag, and says once in the
/// conversation why the lane is off.
pub(super) fn attach(
    data: &mut Map<String, Value>,
    session: &str,
    off: MeaningOff,
    labels: &[String],
) {
    record(data, Some(off));
    let line = crate::semantic_admission::take_meaning_off_notice(session, off);
    if let Some(line) = line {
        data.insert("semantic_notice".to_string(), json!(line));
    }
    if let Some(text) = data.get_mut("text") {
        if let Some(current) = text.as_str() {
            let mut lines = vec![current];
            lines.extend(line);
            lines.extend(labels.iter().map(String::as_str));
            lines.push(TAG);
            *text = json!(lines.join("\n"));
        }
    }
}

/// Ends the answer of a parent folder's search the same way.
pub(crate) fn end_with_meaning_off(body: &mut Value, session: &str, off: MeaningOff) {
    if let Some(data) = body.as_object_mut() {
        data.insert("semantic_status".to_string(), json!(STATUS));
        attach(data, session, off, &[]);
    }
}

/// Drops the note that reranking was skipped when nothing is broken: the Local
/// AI Engine has no reranking model, or it isn't here. The first also
/// happens while search by meaning works, because downloading its model
/// doesn't bring a reranking model along. Any other reason stays.
pub(super) fn rerank_note(note: Option<String>) -> Option<String> {
    use crate::search_state::rerank::synapse::MODEL_REQUIRED;
    note.filter(|note| {
        !note.contains(MODEL_REQUIRED)
            && !note.contains(MeaningOff::EngineNotInstalled.reason())
            && !note.contains(MeaningOff::UnusableGraphics.reason())
    })
}

/// The body of a keyword-only reply while the lane is off, before its labels.
pub(super) fn body(sections: Option<&str>, results: usize) -> String {
    match sections {
        Some(sections) if results == 1 => format!("{sections}\n\nFound 1 result."),
        Some(sections) => format!("{sections}\n\nFound {results} results."),
        None => "No results.".to_string(),
    }
}

#[cfg(test)]
#[path = "meaning_off_tests.rs"]
mod tests;
