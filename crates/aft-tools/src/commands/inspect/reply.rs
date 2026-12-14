use std::collections::HashMap;

use serde_json::{Map, Value};

use crate::list_surfaces::inspect::{attach_inspect_page_envelope, trailer_from_details};

use super::text_gaps;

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
    default_rows: Option<&[Value]>,
) {
    let Some(section) = summary.get("diagnostics") else {
        return;
    };
    if let Some(rows) = default_rows {
        render_default_diagnostics(lines, section, rows);
        return;
    }
    if section["complete"] != false {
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

fn render_default_diagnostics(lines: &mut Vec<String>, summary: &Value, items: &[Value]) {
    let mut more = 0;
    for (severity, cap) in [("error", 10), ("warning", 5)] {
        for (index, item) in items
            .iter()
            .filter(|item| item["severity"] == severity && item["complete"] != false)
            .enumerate()
        {
            if index >= cap {
                more += 1;
                continue;
            }
            let file = item["file"].as_str().unwrap_or("(unknown file)");
            let line = item["line"].as_u64().unwrap_or(0);
            let message = item["message"].as_str().unwrap_or("(no message)");
            lines.push(format!("{file}:{line}: {message}"));
        }
    }
    if more > 0 {
        lines.push(format!("+{more} more; see sections: [\"diagnostics\"]."));
    }
    if lines.is_empty() {
        let mut coverage = std::collections::BTreeMap::new();
        for (producer, counts) in summary["by_producer"].as_object().into_iter().flatten() {
            let language = text_gaps::diagnostic_language(producer);
            *coverage.entry(language).or_insert(true) &=
                counts["errors"] == 0 && counts["warnings"] == 0;
        }
        // A saved compiler result can be clean while the language server has
        // not checked some files. Do not turn that narrower result into an all-clear.
        for gap in ["gaps", "uncovered_file_groups"]
            .into_iter()
            .flat_map(|key| summary[key].as_array().into_iter().flatten())
        {
            let producer = gap["producer"]
                .as_str()
                .or_else(|| gap.pointer("/cause/producer").and_then(Value::as_str));
            if let Some(producer) = producer {
                coverage.remove(&text_gaps::diagnostic_language(producer));
            }
        }
        let checked = coverage
            .into_iter()
            .filter_map(|(language, clean)| clean.then_some(language))
            .collect::<Vec<_>>();
        if !checked.is_empty() {
            lines.push(format!(
                "Errors and warnings: none in {}.",
                text_gaps::joined(&checked, "or")
            ));
        }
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
