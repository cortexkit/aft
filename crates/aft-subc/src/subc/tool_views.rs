//! View templates answered through `tool.views`, keyed by the pins recorded with calls.
use std::sync::LazyLock;

use cortexkit_role_tool_provider::views::{ViewEntry, ViewManifest, ViewsReply, ViewsRequest};
use serde_json::Value;
use subc_protocol::ErrorBody;

#[cfg(test)]
pub(super) mod checker;
pub(super) mod current;
#[cfg(test)]
mod generate;
#[cfg(test)]
mod latest;
#[cfg(test)]
mod read_side;
#[cfg(test)]
mod revision_tests;
mod served;
#[cfg(test)]
mod tests;

use super::rich_ui::notices;
#[cfg(test)]
use super::tool_provider::versions;

pub(crate) const BASH_SEMANTICS: u64 = 3;

pub(crate) fn has_bash_tail(pin: &str) -> bool {
    view(pin).is_some_and(|view| {
        view.tool.as_ref().is_some_and(|tool| tool.name == "bash")
            && view.record_schema.completion_fields.contains_key("tail")
    })
}

pub(crate) fn view(pin: &str) -> Option<&'static ViewManifest> {
    served::VIEWS.view(pin)
}

pub(crate) fn answer(body: Value) -> Result<Value, ErrorBody> {
    let request: ViewsRequest = serde_json::from_value(body).map_err(|_| {
        cortexkit_role_tool_provider::errors::invalid_request("pins", "expected pins array")
    })?;
    request.validate()?;
    let views = request
        .pins
        .iter()
        .map(|pin| {
            (
                pin.clone(),
                view(pin)
                    .cloned()
                    .map(ViewEntry::Manifest)
                    .or_else(|| notices::view(pin).map(ViewEntry::Notice))
                    .unwrap_or(ViewEntry::Unknown),
            )
        })
        .collect();
    let reply = ViewsReply::new(views);
    reply.validate_for(&request)?;
    Ok(serde_json::to_value(reply).expect("view response"))
}

/// The management route serializes this same answer value without an envelope.
/// Definitions are immutable for a process; a catalog revision ships on restart.
pub(crate) fn bus_snapshot() -> &'static [(String, Vec<u8>)] {
    static SNAPSHOT: LazyLock<Vec<(String, Vec<u8>)>> = LazyLock::new(|| {
        served::VIEWS
            .pins()
            .map(|pin| {
                let reply = answer(serde_json::json!({"pins":[pin]})).expect("shipped pin request");
                (
                    pin.clone(),
                    serde_json::to_vec(&reply).expect("view response"),
                )
            })
            .collect()
    });
    &SNAPSHOT
}

pub(crate) fn notice_view_pins() -> impl Iterator<Item = &'static String> {
    notices::view_pins()
}

#[cfg(any(test, all(unix, feature = "test-hooks")))]
pub(crate) fn legacy_pins() -> impl ExactSizeIterator<Item = &'static String> {
    served::VIEWS.legacy.keys()
}

/// Every pin with a tool view, excluding notice views.
#[cfg(test)]
pub(super) fn tool_view_pins() -> impl Iterator<Item = &'static String> {
    legacy_pins()
        .chain(served::VIEWS.versioned.keys())
        .chain(served::VIEWS.read_side.keys())
}

/// A read-side view pin the current catalog serves for `tool`.
#[cfg(test)]
pub(super) fn read_side_pin(tool: &str) -> Option<&'static String> {
    let current: std::collections::BTreeSet<_> = versions::current_pin_tools()
        .filter(|entry| entry.name == tool)
        .map(|entry| entry.schema_pin().encode().unwrap())
        .collect();
    served::VIEWS
        .read_side
        .keys()
        .find(|pin| current.contains(*pin))
}

// Only the read-side sample recorder calls this, and it runs on Unix only.
#[cfg(all(test, unix))]
pub(super) fn is_read_side_pin(pin: &str) -> bool {
    served::VIEWS.read_side.contains_key(pin)
}

#[cfg(test)]
#[path = "tool_views_bus_tests.rs"]
mod bus_tests;
