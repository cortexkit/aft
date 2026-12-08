use std::collections::HashMap;

use serde_json::{Map, Value};

use crate::list_surfaces::inspect::{attach_inspect_page_envelope, trailer_from_details};

use super::{compact_inspect_reason, Sections};

const MACRO_DISABLED: &str = "proc-macro expansion is disabled";
const ANALYZER_WARMING_SUFFIX: &str = " (analyzer warming)";

pub(super) fn metrics_summary_for(payload: &Value) -> Value {
    let mut summary = serde_json::json!({
        "files": payload.get("files").or_else(|| payload.pointer("/totals/file_count")).and_then(Value::as_u64).unwrap_or(0),
        "symbols": payload.get("symbols").or_else(|| payload.pointer("/totals/symbol_count")).and_then(Value::as_u64).unwrap_or(0),
        "loc": payload.get("loc").or_else(|| payload.pointer("/totals/loc")).and_then(Value::as_u64).unwrap_or(0),
    });
    for key in ["symbols_complete", "symbols_counted_files"] {
        if let Some(value) = payload.get(key) {
            summary[key] = value.clone();
        }
    }
    summary
}

pub(super) fn render_skipped_categories(
    lines: &mut Vec<String>,
    summary: &Map<String, Value>,
    sections: &Sections,
) {
    let skipped = summary
        .iter()
        .filter(|(category, value)| {
            value["not_computed"] == true
                && (sections.detail_categories.is_empty()
                    || category
                        .parse()
                        .is_ok_and(|category| sections.includes(category)))
        })
        .collect::<Vec<_>>();
    if skipped.is_empty() {
        return;
    }
    let labels = skipped
        .iter()
        .map(|(category, _)| category.replace('_', " "))
        .collect::<Vec<_>>();
    let mut line = format!(
        "{}: not computed for scoped inspects; run aft_inspect without scope",
        labels.join(", ")
    );
    let background = skipped
        .iter()
        .filter_map(|(category, value)| {
            value["background_reason"].as_str().map(|reason| {
                format!(
                    "{}: {}",
                    category.replace('_', " "),
                    compact_inspect_reason(reason)
                )
            })
        })
        .collect::<Vec<_>>();
    if !background.is_empty() {
        line.push_str(&format!(
            " (background analysis: {})",
            background.join("; ")
        ));
    }
    lines.push(line);
}

pub(super) fn attach_diagnostics_page(
    payload: &Value,
    summary: &mut Value,
    details: &mut Map<String, Value>,
    selected: bool,
    top_k: usize,
    offset: usize,
) {
    let items = payload["items"].as_array();
    if !selected && items.is_none_or(Vec::is_empty) {
        return;
    }
    let mut macro_locations = HashMap::new();
    let findings = items
        .into_iter()
        .flatten()
        .filter(|item| {
            let Some(warming) = macro_disabled_hint(item) else {
                return true;
            };
            let location = (
                item["file"].as_str(),
                item["line"].as_u64(),
                item["column"].as_u64(),
            );
            *macro_locations.entry(location).or_insert(false) |= warming;
            false
        })
        .collect::<Vec<_>>();
    if !macro_locations.is_empty() {
        summary["proc_macro_disabled"] = serde_json::json!({
            "locations": macro_locations.len(),
            "warming_locations": macro_locations.values().filter(|&&warming| warming).count(),
        });
    }
    let total = findings.len();
    let page: Vec<Value> = findings
        .into_iter()
        .skip(offset)
        .take(top_k)
        .cloned()
        .collect();
    let shown = page.len();
    details.insert("diagnostics".into(), Value::Array(page));
    attach_inspect_page_envelope(details, "diagnostics", shown, total, offset);
}

fn macro_disabled_hint(item: &Value) -> Option<bool> {
    if item["source"] != "rust-analyzer" || item["severity"] != "hint" {
        return None;
    }
    let message = item["message"].as_str()?;
    let warmed = message.strip_suffix(ANALYZER_WARMING_SUFFIX);
    let message = warmed.unwrap_or(message);
    // Rust-analyzer may prefix its notice with a macro name such as `tokio::test`.
    let reason = message
        .rsplit_once(": ")
        .map_or(message, |(_, reason)| reason);
    (reason == MACRO_DISABLED).then_some(warmed.is_some())
}

pub(super) fn render_diagnostics_category(
    lines: &mut Vec<String>,
    summary: &Map<String, Value>,
    details: &Map<String, Value>,
) {
    // Unknown totals belong only in the status header. Counts from producers
    // that answered remain useful and must not imply an all-clear total.
    if let Some(producers) = summary
        .get("diagnostics")
        .filter(|section| section["complete"] == false)
        .and_then(|section| section["by_producer"].as_object())
    {
        for (producer, counts) in producers {
            if let (Some(e), Some(w), Some(i), Some(h)) = (
                counts["errors"].as_u64(),
                counts["warnings"].as_u64(),
                counts["info"].as_u64(),
                counts["hints"].as_u64(),
            ) {
                lines.push(format!(
                    "diagnostics: {e} errors, {w} warnings, {i} info, {h} hints from {producer}"
                ));
            }
        }
    } else if !summary
        .get("diagnostics")
        .is_some_and(|section| section["complete"] == false)
    {
        if let Some(line) = crate::subc_format::format_diagnostics_summary_with(
            Some(&Value::Object(summary.clone())),
            true,
        ) {
            lines.push(line);
        }
    }
    if let Some(coverage) = summary
        .get("diagnostics")
        .and_then(|section| section.get("proc_macro_disabled"))
    {
        let locations = coverage["locations"].as_u64().unwrap_or_default();
        let unit = if locations == 1 {
            "location"
        } else {
            "locations"
        };
        let mut line =
            format!("diagnostics coverage: rust-analyzer {MACRO_DISABLED} at {locations} {unit}");
        if let Some(warming) = coverage["warming_locations"].as_u64().filter(|&n| n > 0) {
            line.push_str(&format!(" ({warming} from a warming analyzer)"));
        }
        lines.push(line);
    }
    let trailer = trailer_from_details(details, "diagnostics");
    if trailer.is_none()
        && details
            .get("diagnostics")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
    {
        return;
    }

    if !lines.is_empty() {
        lines.push(String::new());
    }

    let provisional = summary.get("diagnostics").is_some_and(|section| {
        section.get("status").and_then(Value::as_str) == Some("pending")
            || section.get("status").and_then(Value::as_str) == Some("incomplete")
            || section.get("provisional_counts").is_some()
    });
    lines.push(if provisional {
        "diagnostics details (provisional — analyzer not ready; counts excluded from E/W):"
            .to_string()
    } else {
        "diagnostics details:".to_string()
    });

    if let Some(items) = details.get("diagnostics").and_then(Value::as_array) {
        for item in items {
            if let Some(d) = item.as_object() {
                let severity = d
                    .get("severity")
                    .and_then(Value::as_str)
                    .unwrap_or("information");
                let message = d
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("(no message)");
                let source = d.get("source").and_then(Value::as_str);
                let suffix = source.map(|s| format!(" [{s}]")).unwrap_or_default();
                lines.push(format!(
                    "- {} {} {}{}",
                    format_diagnostic_location(d),
                    severity,
                    message,
                    suffix
                ));
            }
        }
    }
    if let Some(trailer) = trailer {
        lines.push(trailer);
    }
}

fn format_diagnostic_location(d: &Map<String, Value>) -> String {
    let file = d
        .get("file")
        .and_then(Value::as_str)
        .unwrap_or("(unknown file)");
    let line = d.get("line").and_then(Value::as_u64);
    let column = d.get("column").and_then(Value::as_u64);
    match (line, column) {
        (None, _) => file.to_string(),
        (Some(line), None) => format!("{file}:{line}"),
        (Some(line), Some(col)) => format!("{file}:{line}:{col}"),
    }
}
