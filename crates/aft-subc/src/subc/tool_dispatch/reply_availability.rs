use serde_json::Value;

use crate::{host_tool_names, tool_gate::canonical_tool_name};

const MAX_ENTRIES: usize = 64;
const MAX_NAME_BYTES: usize = 64;

/// Remove reply metadata before decoding the call, so it cannot change
/// argument validation or the identity of a retried call.
pub(super) fn take_not_offered(envelope: &mut Value) -> Vec<String> {
    let Some(value) = envelope
        .as_object_mut()
        .and_then(|object| object.remove("tools_not_offered"))
    else {
        return Vec::new();
    };
    if let Some(names) = parse_not_offered(&value) {
        return names;
    }
    tracing::warn!(
        "a call named the tools that its app lacks in an unknown form; the list is ignored"
    );
    Vec::new()
}

fn parse_not_offered(value: &Value) -> Option<Vec<String>> {
    let entries = value
        .as_array()
        .filter(|entries| entries.len() <= MAX_ENTRIES)?;
    let mut names = Vec::new();
    for entry in entries {
        let name = entry.as_str().filter(|name| name.len() <= MAX_NAME_BYTES)?;
        if host_tool_names::supports_tool(name) {
            names.push(canonical_tool_name(name).unwrap_or(name).to_owned());
        }
    }
    names.sort_unstable();
    names.dedup();
    Some(names)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn reply_availability_accepts_known_bare_names_and_ignores_unknown_names() {
        let mut envelope = json!({
            "name": "read",
            "arguments": {"tools_not_offered": ["edit"]},
            "tools_not_offered": ["bash_status", "import", "patch", "unknown", "zoom", "zoom"]
        });
        assert_eq!(
            take_not_offered(&mut envelope),
            ["aft_zoom", "apply_patch", "bash_status", "import"]
        );
        assert_eq!(
            envelope,
            json!({"name": "read", "arguments": {"tools_not_offered": ["edit"]}})
        );
        assert!(take_not_offered(&mut envelope).is_empty());
        assert!(parse_not_offered(&json!(vec!["read"; MAX_ENTRIES])).is_some());
    }

    #[test]
    fn reply_availability_ignores_a_malformed_list_as_a_whole() {
        for value in [
            json!(null),
            json!("read"),
            json!({}),
            json!(["read", 2]),
            json!(["read", "x".repeat(MAX_NAME_BYTES + 1)]),
            json!(vec!["read"; MAX_ENTRIES + 1]),
        ] {
            assert!(parse_not_offered(&value).is_none(), "{value}");
            let mut envelope = json!({"name": "read", "tools_not_offered": value});
            assert!(take_not_offered(&mut envelope).is_empty());
            assert_eq!(envelope, json!({"name": "read"}));
        }
    }
}
