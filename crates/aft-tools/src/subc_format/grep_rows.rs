use serde_json::Value;

pub(super) fn render(row: &Value) -> String {
    let file = row.get("file").and_then(Value::as_str).unwrap_or("unknown");
    let line = row.get("line").and_then(Value::as_u64).unwrap_or(0);
    let text = row
        .get("line_text")
        .or_else(|| row.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("");
    match row["place"].as_str() {
        Some(place) => format!("{file}:{line}: {text} [{place}]"),
        None => format!("{file}:{line}: {text}"),
    }
}
