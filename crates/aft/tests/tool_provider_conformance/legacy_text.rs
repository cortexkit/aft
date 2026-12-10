use serde::Deserialize;
use serde_json::Value;
use std::sync::OnceLock;

#[derive(Deserialize)]
struct Overlay {
    tool: String,
    arguments: Value,
    code: String,
    approved_row: String,
    pre_flip_source: String,
    before: String,
    after: String,
}

/// Apply approved prose changes to the archived oracle, not to the live reply.
/// The legacy envelope and all bytes outside the approved wording stay pinned.
pub(super) fn apply(tool: &str, arguments: &Value, mut reply: Value) -> Value {
    static OVERLAYS: OnceLock<Vec<Overlay>> = OnceLock::new();
    let overlays = OVERLAYS.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../fixtures/tool_provider_legacy_text_overlays.json"
        ))
        .expect("valid legacy text overlay fixture")
    });
    let Some(overlay) = overlays
        .iter()
        .find(|overlay| overlay.tool == tool && &overlay.arguments == arguments)
    else {
        return reply;
    };
    assert_eq!(reply["structuredContent"]["code"], overlay.code);
    for path in [
        "/content/0/text",
        "/structuredContent/message",
        "/structuredContent/text",
    ] {
        let value = reply.pointer_mut(path).expect("archived text field");
        let old = value.as_str().expect("archived text is a string");
        let before = overlay.before.as_str();
        assert_eq!(
            old.matches(before).count(),
            1,
            "{} at {path} must match {}",
            overlay.approved_row,
            overlay.pre_flip_source
        );
        *value = Value::String(old.replacen(before, &overlay.after, 1));
    }
    reply
}
