//! Adds optional drawing data only after the normal reply has been built.
//! Leaving the body untouched on overflow keeps the original response's status,
//! size decision, and byte representation independent of the display consumer.

use aft_tools::harness_display::{Harness, KEY};
use serde_json::{value::RawValue, Value};

const PREFIX: &[u8] = b",\"_meta\":{\"cortexkit/harness-display\":";

pub(super) fn format(value: &Value) -> Option<Harness> {
    if value["metadata"].is_object() {
        Some(Harness::OpenCode)
    } else if value["details"].is_object() {
        Some(Harness::Pi)
    } else {
        None
    }
}

pub(super) fn present(body: &[u8]) -> bool {
    let key = b"\"cortexkit/harness-display\":";
    body.windows(key.len()).any(|window| window == key)
}

pub(super) fn strip_unless(result: &mut Value, form: Option<Harness>) {
    if form.is_none()
        || result["_meta"]
            .get(KEY)
            .is_some_and(|value| format(value) != form)
    {
        aft_base::protocol::remove_harness_display(result);
    }
}

pub(super) fn append(body: &mut Vec<u8>, value: &Value, limit: usize) {
    let Ok(data) = serde_json::to_vec(value) else {
        tracing::debug!("a tool call's display data is left out: it can't be written as JSON");
        return;
    };
    if body.last() != Some(&b'}') || body.len() + PREFIX.len() + data.len() + 1 > limit {
        tracing::debug!("a tool call's display data is left out: the reply has no room for it");
        return;
    }
    #[derive(serde::Deserialize)]
    struct Status {
        #[serde(rename = "isError")]
        is_error: bool,
    }
    if !serde_json::from_slice::<Status>(body).is_ok_and(|status| !status.is_error) {
        return;
    }
    body.pop();
    body.extend_from_slice(PREFIX);
    body.extend_from_slice(&data);
    body.extend_from_slice(b"}}");
}

pub(super) fn take(body: &mut Vec<u8>) -> Option<Value> {
    if !present(body) {
        return None;
    }
    #[derive(serde::Deserialize)]
    struct Result<'a> {
        #[serde(rename = "_meta", borrow)]
        meta: Meta<'a>,
    }
    #[derive(serde::Deserialize)]
    struct Meta<'a> {
        #[serde(rename = "cortexkit/harness-display", borrow)]
        display: &'a RawValue,
    }
    let Result { meta } = serde_json::from_slice(body).ok()?;
    // The writer appends this field last. Remove just our suffix and keep
    // the original result bytes for clients that did not opt in to this display format.
    let start = (meta.display.get().as_ptr() as usize)
        .checked_sub(body.as_ptr() as usize + PREFIX.len())?;
    if body.get(start..start + PREFIX.len()) != Some(PREFIX)
        || body.len() != start + PREFIX.len() + meta.display.get().len() + 2
    {
        return None;
    }
    let value = serde_json::from_str(meta.display.get()).ok()?;
    body.truncate(start);
    body.push(b'}');
    Some(value)
}

pub(super) fn take_from_frame(frame: &mut subc_protocol::Frame) -> Option<Value> {
    let value = take(&mut frame.body)?;
    frame.header.len = u32::try_from(frame.body.len()).expect("the frame body only shrank");
    Some(value)
}
