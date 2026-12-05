//! Immutable display bodies. None of these values are part of a tool reply.
#[cfg(feature = "test-hooks")]
use std::collections::BTreeMap;

use cortexkit_role_tool_display::canonical_body;
#[cfg(feature = "test-hooks")]
use cortexkit_role_tool_display::{FieldKind, RecordSchema};
use serde_json::{json, Map, Value};

#[cfg(feature = "test-hooks")]
pub fn bash_schema() -> RecordSchema {
    RecordSchema::new(
        "aft/bash/1",
        1,
        BTreeMap::from([
            ("taskId".into(), FieldKind::Id),
            ("phase".into(), FieldKind::Code),
            ("exitCode".into(), FieldKind::Integer),
            ("outputBytes".into(), FieldKind::Integer),
            ("endReason".into(), FieldKind::Code),
            ("runDurationMs".into(), FieldKind::Integer),
            ("execution".into(), FieldKind::Code),
            ("target".into(), FieldKind::Code),
        ]),
    )
}

#[cfg(feature = "test-hooks")]
pub fn files_schema() -> RecordSchema {
    let mut fields = BTreeMap::new();
    for name in [
        "fileCount",
        "modifiedCount",
        "createdCount",
        "deletedCount",
        "movedCount",
        "addedLines",
        "removedLines",
    ] {
        fields.insert(name.into(), FieldKind::Integer);
    }
    fields.insert("path".into(), FieldKind::ProjectPath);
    RecordSchema::new("aft/files/1", 1, fields)
}

pub fn object(value: Value) -> Map<String, Value> {
    value
        .as_object()
        .expect("display body is an object")
        .clone()
}

pub fn size(value: &Value) -> usize {
    canonical_body(value.as_object().expect("display object")).map_or(usize::MAX, |v| v.len())
}

/// Budget the escaped canonical document, including omission counters, not just
/// the unescaped text. Security omissions must be made before this size cut.
/// A producer that read only part of its output marks the body `truncated`
/// with the unread bytes in `omittedBytes`; the cut adds its own to those.
pub fn cut_detail(mut body: Value, limit: usize) -> Option<Value> {
    if size(&body) <= limit {
        return Some(body);
    }
    // A write preview is only accurate if kept whole. Omit it before cutting
    // any of the existing file details so the page can fall back to input code.
    if body.as_object_mut()?.remove("savedText").is_some() && size(&body) <= limit {
        return Some(body);
    }
    let mut omitted_bytes = body["omittedBytes"].as_u64().unwrap_or(0) as usize;
    let mut omitted_items = body["omittedItems"].as_u64().unwrap_or(0) as usize;
    body["truncated"] = json!(true);
    body["omittedItems"] = json!(omitted_items);
    body["omittedBytes"] = json!(omitted_bytes);
    while body.get("hunks").is_some() && size(&body) > limit {
        let hunks = body["hunks"].as_array_mut()?;
        let Some(last) = hunks.last_mut() else { break };
        let lines = last["lines"].as_array_mut()?;
        let line = lines.pop()?;
        omitted_bytes += line["text"].as_str()?.len();
        omitted_items += 1;
        if lines.is_empty() {
            hunks.pop();
        }
        body["omittedItems"] = json!(omitted_items);
        body["omittedBytes"] = json!(omitted_bytes);
    }
    if body.get("files").is_some() {
        let files = body["files"].as_array_mut()?;
        // Stable path/operation order is retained. Drop diff content before an
        // entry, so a large diff cannot hide the other changed files.
        for file in files.iter_mut().rev() {
            if let Some(diff) = file.as_object_mut()?.remove("diff") {
                omitted_bytes += diff.as_str()?.len();
                file["diffOmitted"] = json!(true);
            }
        }
        body["omittedBytes"] = json!(omitted_bytes);
        while size(&body) > limit {
            if let Some(failure) = body
                .get_mut("patchFailures")
                .and_then(Value::as_array_mut)
                .and_then(Vec::pop)
            {
                omitted_items += 1;
                omitted_bytes += failure["path"].as_str()?.len();
                omitted_bytes += failure["hunks"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .flat_map(|hunk| hunk["lines"].as_array().into_iter().flatten())
                    .filter_map(|line| line["text"].as_str())
                    .map(str::len)
                    .sum::<usize>();
                body["omittedItems"] = json!(omitted_items);
                body["omittedBytes"] = json!(omitted_bytes);
                continue;
            }
            let file = body["files"].as_array_mut()?.pop()?;
            if let Some(diff) = file.get("diff").and_then(Value::as_str) {
                omitted_bytes += diff.len();
            }
            omitted_items += 1;
            body["omittedItems"] = json!(omitted_items);
            body["omittedBytes"] = json!(omitted_bytes);
        }
    } else {
        let names = ["stderr", "stdout", "pty"];
        for name in names {
            while size(&body) > limit {
                let Some(text) = body.get(name).and_then(Value::as_str) else {
                    break;
                };
                if text.is_empty() {
                    break;
                }
                let mut keep = text.len().saturating_sub((size(&body) - limit).max(1));
                while !text.is_char_boundary(keep) {
                    keep -= 1;
                }
                omitted_bytes += text.len() - keep;
                let kept = text[..keep].to_owned();
                body[name] = json!(kept);
                body["omittedBytes"] = json!(omitted_bytes);
            }
        }
    }
    (size(&body) <= limit).then_some(body)
}
