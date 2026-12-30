//! Adds optional drawing data only after the normal reply has been built.
//! Leaving the body untouched on overflow keeps the original response's status,
//! size decision, and byte representation independent of the display consumer.

use aft_tools::harness_display::{Harness, KEY};
use serde_json::{value::RawValue, Value};

const PREFIX: &[u8] = b",\"_meta\":{\"cortexkit/harness-display\":";

pub(super) fn format(value: &Value) -> Option<Harness> {
    if value["metadata"].is_object() {
        Some(Harness::OpenCode)
    } else if value["details"].is_object() || value.get("structured").is_some() {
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
    let path = result.get_mut("_meta").and_then(|meta| meta.get_mut(KEY));
    if let Some(value) = path {
        discard_structured(value);
    }
    if form.is_none()
        || result["_meta"]
            .get(KEY)
            .is_some_and(|value| format(value) != form)
    {
        aft_base::protocol::remove_harness_display(result);
    }
}

pub(super) fn discard_structured(value: &mut Value) {
    if let Some(fields) = value.as_object_mut() {
        fields.remove("structured");
    }
}

pub(super) fn append(body: &mut Vec<u8>, value: &Value, limit: usize) {
    #[derive(serde::Deserialize)]
    struct Status {
        #[serde(rename = "isError")]
        is_error: bool,
    }
    if body.last() != Some(&b'}')
        || !serde_json::from_slice::<Status>(body).is_ok_and(|status| !status.is_error)
    {
        return;
    }
    if value["structured"]["type"] != "image" || sends_image(body) {
        if append_if_fits(body, value, limit) {
            return;
        }
    }
    // Both sidecars are optional, but the result itself has already passed
    // the transport's size checks and must not be changed to make them fit.
    if value.get("structured").is_some() {
        let mut details = value.clone();
        discard_structured(&mut details);
        if append_if_fits(body, &details, limit) {
            return;
        }
    }
    tracing::debug!("a tool call's display data is left out: the reply has no room for it");
}

fn append_if_fits(body: &mut Vec<u8>, value: &Value, limit: usize) -> bool {
    if value.as_object().is_none_or(serde_json::Map::is_empty) {
        return false;
    }
    let Ok(data) = serde_json::to_vec(value) else {
        return false;
    };
    if body.len() + PREFIX.len() + data.len() + 1 > limit {
        return false;
    }
    body.pop();
    body.extend_from_slice(PREFIX);
    body.extend_from_slice(&data);
    body.extend_from_slice(b"}}");
    true
}

fn sends_image(body: &[u8]) -> bool {
    #[derive(serde::Deserialize)]
    struct Content {
        content: Vec<Block>,
    }
    #[derive(serde::Deserialize)]
    struct Block {
        #[serde(rename = "type")]
        kind: String,
    }
    serde_json::from_slice::<Content>(body)
        .is_ok_and(|reply| reply.content.iter().any(|block| block.kind == "image"))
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn structured_display_yields_to_details_then_to_content() {
        let body = br#"{"content":[{"type":"text","text":"unchanged"}],"isError":false}"#;
        let details = json!({"details": {"title": "note"}});
        let both = json!({"details": details["details"], "structured": "x".repeat(200)});
        let limit_with_details = body.len() + PREFIX.len() + details.to_string().len() + 1;
        for (limit, expected) in [
            (4096, Some(both.clone())),
            (limit_with_details, Some(details)),
            (body.len(), None),
        ] {
            let mut projected = body.to_vec();
            append(&mut projected, &both, limit);
            assert_eq!(take(&mut projected), expected);
            assert_eq!(projected, body);
        }
    }

    #[test]
    fn structured_image_requires_a_successful_reply_with_pixels() {
        let details = json!({"details": {"title": "note"}});
        let both = json!({"details": details["details"], "structured": {"type": "image", "mimeType": "image/png", "note": "note"}});
        for (content, is_error, expected) in [
            (
                json!([{"type":"text", "text":"note"}]),
                false,
                Some(details),
            ),
            (
                json!([{"type":"image", "mimeType":"image/png", "data":"AQID"}]),
                false,
                Some(both.clone()),
            ),
            (json!([{"type":"text", "text":"refused"}]), true, None),
        ] {
            let original =
                serde_json::to_vec(&json!({"content": content, "isError": is_error})).unwrap();
            let mut body = original.clone();
            append(&mut body, &both, 4096);
            assert_eq!(take(&mut body), expected);
            assert_eq!(body, original);
        }
    }
}
