use super::{json, live_task, Value};
use crate::bash_background::buffer::StructuredOutput;

const MAX_BYTES: usize = 1024 * 1024;

/// Project the Pi script value from the authorized native reply. The writer
/// still checks that an image is present before sending an image descriptor.
pub fn project_structured(tool: &str, reply: &Value, schema: &Value) -> Option<Value> {
    if reply["success"] == false || reply["code"] == "permission_required" {
        return None;
    }
    let value = match tool {
        "bash" => bash(reply)?,
        "read" => read(reply)?,
        "grep" => list(reply, schema, "matches"),
        "search" => list(reply, schema, "results"),
        _ => return None,
    };
    (json_len(&value)? <= MAX_BYTES).then_some(value)
}

fn json_len(value: &Value) -> Option<usize> {
    serde_json::to_vec(value).ok().map(|bytes| bytes.len())
}

fn bash(reply: &Value) -> Option<Value> {
    if live_task(reply) {
        return Some(json!({"task_id": reply["task_id"], "status": "running"}));
    }
    let capture = &reply["structured_output"];
    let output = capture["output"]
        .as_str()
        .or_else(|| reply["output"].as_str())
        .unwrap_or_default();
    let truncated = capture["truncated"]
        .as_bool()
        .unwrap_or(reply["truncated"] == true);
    let full_path = capture["full_output_path"].as_str().or_else(|| {
        (capture.is_null() && truncated)
            .then(|| reply["output_path"].as_str())
            .flatten()
    });
    let tenths = (reply["duration_ms"].as_f64().unwrap_or_default() / 100.0 + 0.5).floor();
    let seconds = if tenths % 10.0 == 0.0 {
        json!((tenths / 10.0) as i64)
    } else {
        json!(tenths / 10.0)
    };
    let mut value = json!({
        "output": output,
        "truncated": truncated,
        "exit_code": reply["exit_code"].as_number().cloned().map_or_else(|| json!(-1), Value::Number),
        "wall_time_seconds": seconds,
    });
    for (field, text) in [
        ("full_output_path", full_path),
        ("full_output_error", capture["full_output_error"].as_str()),
        (
            "remote_result_warning",
            reply["remote_result_warning"].as_str(),
        ),
    ] {
        if let Some(text) = text {
            value[field] = json!(text);
        }
    }
    if json_len(&value)? > MAX_BYTES {
        value["truncated"] = Value::Bool(true);
        if value.get("full_output_path").is_none() {
            if let Some(path) = reply["output_path"].as_str() {
                value["full_output_path"] = json!(path);
            }
        }
        value["output"] = json!("");
        let room = MAX_BYTES.checked_sub(json_len(&value)?)?;
        value["output"] = json!(StructuredOutput::json_prefix(output, room).unwrap_or(output));
    }
    Some(value)
}

fn read(reply: &Value) -> Option<Value> {
    let text = reply["text"].as_str().unwrap_or_default();
    if let Some(part) = reply["attachments"]
        .as_array()
        .and_then(|parts| parts.first())
    {
        let mime = part["mime"].as_str().unwrap_or_default();
        if part["kind"] == "image" || mime.starts_with("image/") {
            return Some(json!({"type": "image", "mimeType": mime, "note": text}));
        }
        if part["kind"] == "pdf" || mime == "application/pdf" {
            return Some(json!(format!(
                "{text}\nPDFs aren't supported on the Pi harness yet."
            )));
        }
        return Some(json!(text));
    }
    Some(json!(reply["raw_text"].as_str().unwrap_or(text)))
}

fn list(reply: &Value, schema: &Value, field: &str) -> Value {
    let rows = reply[field]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    // Grep's cursor advances by the rendered prefix, not by all candidate rows.
    let rows = if field == "matches" && reply["output_byte_capped"] == true {
        reply["rendered_matches"]
            .as_u64()
            .and_then(|count| usize::try_from(count).ok())
            .and_then(|count| rows.get(..count))
            .unwrap_or(rows)
    } else {
        rows
    };
    let properties = schema["properties"]
        .as_object()
        .expect("Pi list schemas have properties");
    Value::Object(
        properties
            .iter()
            .filter_map(|(name, property)| {
                let value = if name == field {
                    Value::Array(
                        rows.iter()
                            .map(|row| pick_by_schema(row, &property["items"]))
                            .collect(),
                    )
                } else {
                    pick_by_schema(reply.get(name)?, property)
                };
                Some((name.clone(), value))
            })
            .collect(),
    )
}

fn pick_by_schema(value: &Value, schema: &Value) -> Value {
    if let (Some(record), Some(properties)) = (value.as_object(), schema["properties"].as_object())
    {
        return Value::Object(
            properties
                .iter()
                .filter_map(|(name, property)| {
                    Some((name.clone(), pick_by_schema(record.get(name)?, property)))
                })
                .collect(),
        );
    }
    if let (Some(items), Some(values)) = (schema.get("items"), value.as_array()) {
        return Value::Array(
            values
                .iter()
                .map(|value| pick_by_schema(value, items))
                .collect(),
        );
    }
    value.clone()
}
