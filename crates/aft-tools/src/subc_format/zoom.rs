//! How `zoom` shows a symbol, a range of lines or a part of a document.

use serde_json::Value;

use super::{string_array, FormatContext};

pub(super) fn format_zoom(data: &Value, ctx: &FormatContext) -> String {
    if let Some(text) = data.get("text").and_then(Value::as_str) {
        return text.to_string();
    }
    if let Some(entries) = data.get("targets").and_then(Value::as_array) {
        return format_zoom_multi_target_result(entries);
    }

    let target_label = ctx.zoom_target_label.as_deref().unwrap_or("(no target)");
    if let Some((names, responses)) = unwrap_rust_zoom_batch_envelope(data) {
        return format_zoom_batch_result(target_label, &names, &responses);
    }
    format_zoom_text(target_label, data)
}

fn format_zoom_multi_target_result(entries: &[Value]) -> String {
    let has_ambiguity = entries
        .iter()
        .any(|entry| is_zoom_ambiguity(&entry["response"]));
    let rendered = entries
        .iter()
        .map(|entry| {
            let target_label = entry
                .get("targetLabel")
                .and_then(Value::as_str)
                .filter(|label| !label.is_empty())
                .unwrap_or("(no target)");
            let name = entry.get("name").and_then(Value::as_str).unwrap_or("");
            let response = entry.get("response");
            if response
                .and_then(|response| response.get("success"))
                .and_then(Value::as_bool)
                == Some(false)
            {
                let message = response
                    .and_then(|response| response.get("message"))
                    .and_then(Value::as_str)
                    .filter(|message| !message.is_empty())
                    .unwrap_or("zoom failed");
                return (
                    false,
                    format!("Symbol \"{name}\" not found in {target_label}: {message}"),
                );
            }
            match response {
                Some(response) => (
                    !is_zoom_ambiguity(response),
                    format_zoom_text(target_label, response),
                ),
                None => (
                    false,
                    format!("Symbol \"{name}\" not found in {target_label}: missing zoom response"),
                ),
            }
        })
        .collect::<Vec<_>>();

    format_zoom_batch_sections(rendered, has_ambiguity)
}

fn unwrap_rust_zoom_batch_envelope(data: &Value) -> Option<(Vec<String>, Vec<Value>)> {
    let symbols = data.get("symbols")?.as_array()?;
    if symbols.is_empty() {
        return None;
    }

    let mut names = Vec::with_capacity(symbols.len());
    let mut responses = Vec::with_capacity(symbols.len());
    for entry in symbols {
        let row = entry.as_object()?;
        let name = row.get("name")?.as_str()?;
        let response = row.get("response")?;
        if response.is_null() {
            return None;
        }
        names.push(name.to_string());
        responses.push(response.clone());
    }
    Some((names, responses))
}

fn format_zoom_batch_result(target_label: &str, symbols: &[String], responses: &[Value]) -> String {
    let entries = symbols
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let response = responses.get(index);
            if response
                .and_then(|r| r.get("success"))
                .and_then(Value::as_bool)
                == Some(false)
            {
                let message = response
                    .and_then(|r| r.get("message"))
                    .and_then(Value::as_str)
                    .filter(|message| !message.is_empty())
                    .unwrap_or("zoom failed");
                return (false, format!("Symbol \"{name}\" not found: {message}"));
            }
            match response {
                Some(response) => (
                    !is_zoom_ambiguity(response),
                    format_zoom_text(target_label, response),
                ),
                None => (
                    false,
                    format!("Symbol \"{name}\" not found: missing zoom response"),
                ),
            }
        })
        .collect::<Vec<_>>();

    format_zoom_batch_sections(entries, responses.iter().any(is_zoom_ambiguity))
}

fn is_zoom_ambiguity(response: &Value) -> bool {
    response["kind"] == crate::commands::zoom::AMBIGUOUS_SYMBOL_KIND
}

fn format_zoom_batch_sections(entries: Vec<(bool, String)>, has_ambiguity: bool) -> String {
    let unresolved = entries.iter().filter(|(resolved, _)| !resolved).count();
    let mut sections = Vec::new();
    if has_ambiguity {
        sections.push(format!(
            "Incomplete zoom results: {unresolved} of {} symbols unresolved.",
            entries.len()
        ));
    } else if unresolved != 0 {
        sections.push("Incomplete zoom results: one or more symbols failed.".to_string());
    }
    sections.extend(entries.into_iter().map(|(_, content)| content));
    sections.join("\n\n")
}

const ZOOM_CALL_ANNOTATION_LIMIT: usize = 15;

pub(super) fn format_zoom_text(target_label: &str, response: &Value) -> String {
    let range = response.get("range");
    let start_line = range
        .and_then(|range| range.get("start_line"))
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let end_line = range
        .and_then(|range| range.get("end_line"))
        .and_then(Value::as_i64)
        .unwrap_or(start_line);
    let kind = response
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("symbol");
    let name = response.get("name").and_then(Value::as_str).unwrap_or("");
    let content_text = response
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("");
    if response["document_pending"] == true {
        return content_text.to_owned();
    }
    if kind == "document_cells" {
        let notice = response["document_notice"].as_str().unwrap_or_default();
        return format!("{target_label} [{name}]\n\n{content_text}{notice}");
    }
    if is_zoom_ambiguity(response) {
        return format!("{target_label}\n\n{content_text}");
    }
    let context_before = string_array(response.get("context_before"));
    let context_after = string_array(response.get("context_after"));

    let header = if kind == "lines" {
        format!("{target_label}:{start_line}-{end_line}")
    } else {
        format!("{target_label}:{start_line}-{end_line} [{kind} {name}]")
            .trim_end()
            .to_string()
    };

    let mut content_lines = content_text.split('\n').collect::<Vec<_>>();
    if content_lines.last() == Some(&"") {
        content_lines.pop();
    }

    let last_displayed_line = end_line + context_after.len() as i64;
    let gutter_width = last_displayed_line.max(1).to_string().len();
    let mut out = vec![header, String::new()];

    let mut line_no = start_line - context_before.len() as i64;
    for text in &context_before {
        out.push(format_zoom_line(line_no, gutter_width, text));
        line_no += 1;
    }
    let scan_warning = response["document_scan_warning"].as_str();
    let scan_line = response["document_scan_warning_line"].as_i64();
    for text in content_lines {
        out.push(format_zoom_line(line_no, gutter_width, text));
        if scan_line == Some(line_no) {
            if let Some(warning) = scan_warning {
                out.push(warning.to_owned());
            }
        }
        line_no += 1;
    }
    for text in &context_after {
        out.push(format_zoom_line(line_no, gutter_width, text));
        line_no += 1;
    }

    let annotations = response.get("annotations");
    let calls_out = annotations
        .and_then(|annotations| annotations.get("calls_out"))
        .and_then(Value::as_array);
    let other_calls = annotations
        .and_then(|annotations| annotations.get("other_calls"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if calls_out.is_some_and(|calls| !calls.is_empty()) || other_calls > 0 {
        if let Some(calls_out) = calls_out.filter(|calls| !calls.is_empty()) {
            append_zoom_annotation_calls(&mut out, "calls_out", calls_out);
        } else {
            out.push(String::new());
            out.push("──── calls_out".to_string());
        }
        if other_calls > 0 {
            out.push(format!("  +{other_calls} other calls"));
        }
    }

    let called_by = annotations
        .and_then(|annotations| annotations.get("called_by"))
        .and_then(Value::as_array);
    if let Some(called_by) = called_by.filter(|calls| !calls.is_empty()) {
        append_zoom_annotation_calls(&mut out, "called_by (this file)", called_by);
    }
    if let Some(notice) = response["document_notice"].as_str() {
        out.push(notice.into());
    }

    out.join("\n")
}

fn append_zoom_annotation_calls(out: &mut Vec<String>, section: &str, calls: &[Value]) {
    out.push(String::new());
    out.push(format!("──── {section}"));
    for call in calls.iter().take(ZOOM_CALL_ANNOTATION_LIMIT) {
        out.push(format_zoom_call_ref(call));
    }
    if calls.len() > ZOOM_CALL_ANNOTATION_LIMIT {
        out.push(format!(
            "  +{} more",
            calls.len() - ZOOM_CALL_ANNOTATION_LIMIT
        ));
    }
}

fn format_zoom_line(line_no: i64, gutter_width: usize, text: &str) -> String {
    format!("{line_no:>gutter_width$}: {text}")
}

fn format_zoom_call_ref(call: &Value) -> String {
    let name = call.get("name").and_then(Value::as_str).unwrap_or("");
    let line = call.get("line").and_then(Value::as_i64).unwrap_or(0);
    let extra = call
        .get("extra_count")
        .and_then(Value::as_i64)
        .filter(|count| *count > 0)
        .map(|count| format!(" +{count}"))
        .unwrap_or_default();
    format!("  {name} (line {line}){extra}")
}
