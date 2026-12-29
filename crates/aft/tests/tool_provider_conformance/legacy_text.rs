use serde::Deserialize;
use serde_json::{json, Value};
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

pub(super) const INVALID_REGEX: &str = r"\q";

pub(super) fn archived_regex_arguments(tool: &str, arguments: &Value) -> Option<Value> {
    (matches!(tool, "grep" | "search") && arguments == &json!({"pattern": INVALID_REGEX}))
        .then(|| json!({"pattern": "["}))
}

fn update_regex_probe(tool: &str, arguments: &Value, mut reply: Value) -> Value {
    if archived_regex_arguments(tool, arguments).is_none() {
        return reply;
    }
    // Grep and search now read a bare `[` as a literal bracket. The invalid
    // escape keeps the archived refusal envelope; only its echoed pattern and
    // diagnostic differ.
    assert_eq!(reply["structuredContent"]["code"], "invalid_pattern");
    assert_eq!(reply["structuredContent"]["pattern"], "[");
    reply["structuredContent"]["pattern"] = json!(INVALID_REGEX);
    let before = "regex parse error:\n    [\n    ^\nerror: unclosed character class";
    let after = "regex parse error:\n    \\q\n    ^^\nerror: unrecognized escape sequence";
    for path in [
        "/content/0/text",
        "/structuredContent/message",
        "/structuredContent/text",
    ] {
        let value = reply.pointer_mut(path).expect("archived text field");
        let old = value.as_str().expect("archived text is a string");
        assert_eq!(old.matches(before).count(), 1, "{tool} at {path}");
        *value = json!(old.replacen(before, after, 1));
    }
    reply
}

/// Apply approved prose changes to the archived oracle, not to the live reply.
/// The legacy envelope and all bytes outside the approved wording stay pinned.
pub(super) fn apply(tool: &str, arguments: &Value, mut reply: Value) -> Value {
    reply = update_regex_probe(tool, arguments, reply);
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
