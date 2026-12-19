//! Immutable display bodies. None of these values are part of a tool reply.
#[cfg(test)]
use std::collections::BTreeMap;

use cortexkit_role_tool_display::canonical_body;
#[cfg(test)]
use cortexkit_role_tool_display::{FieldKind, RecordSchema};
use serde_json::{json, Map, Value};

#[cfg(any(test, all(unix, feature = "test-hooks")))]
mod aft_outline;
#[cfg(any(test, all(unix, feature = "test-hooks")))]
mod aft_search;
#[cfg(any(test, all(unix, feature = "test-hooks")))]
mod aft_zoom;
#[cfg(any(test, all(unix, feature = "test-hooks")))]
mod bash_kill;
#[cfg(any(test, all(unix, feature = "test-hooks")))]
mod bash_status;
#[cfg(any(test, all(unix, feature = "test-hooks")))]
mod bash_watch;
#[cfg(any(test, all(unix, feature = "test-hooks")))]
mod fields;
#[cfg(any(test, all(unix, feature = "test-hooks")))]
mod glob;
#[cfg(any(test, all(unix, feature = "test-hooks")))]
mod grep;
#[cfg(any(test, all(unix, feature = "test-hooks")))]
mod read;
#[cfg(any(test, all(unix, feature = "test-hooks")))]
pub(in crate::subc) mod registry;

#[cfg(test)]
pub(crate) fn bash_schema() -> RecordSchema {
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

#[cfg(test)]
pub(crate) fn files_schema() -> RecordSchema {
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

pub(crate) fn object(value: Value) -> Map<String, Value> {
    value
        .as_object()
        .expect("display body is an object")
        .clone()
}

fn size(value: &Value) -> usize {
    canonical_body(value.as_object().expect("display object")).map_or(usize::MAX, |v| v.len())
}

const MAX_BASH_END_BYTES: usize = 64 * 1024;

fn escaped_char_bytes(ch: char) -> usize {
    match ch {
        '"' | '\\' | '\u{8}' | '\t' | '\n' | '\u{c}' | '\r' => 2,
        '\0'..='\u{1f}' => 6,
        _ => ch.len_utf8(),
    }
}

fn escaped_bytes(text: &str) -> usize {
    text.chars().map(escaped_char_bytes).sum()
}

fn newline_count(text: &str) -> u64 {
    text.bytes().filter(|&b| b == b'\n').count() as u64
}

fn fit_start(text: &str, budget: usize) -> &str {
    let mut remaining = budget;
    let end = text.char_indices().find_map(|(i, ch)| {
        match remaining.checked_sub(escaped_char_bytes(ch)) {
            Some(left) => {
                remaining = left;
                None
            }
            None => Some(i),
        }
    });
    let Some(end) = end else { return text };
    let keep = &text[..end];
    &keep[..keep.rfind('\n').map_or(end, |i| i + 1)]
}

fn fit_end(text: &str, budget: usize) -> (&str, usize) {
    let mut remaining = budget;
    let mut start = text.len();
    for (i, ch) in text.char_indices().rev() {
        let Some(left) = remaining.checked_sub(escaped_char_bytes(ch)) else {
            break;
        };
        if text.len() - i > MAX_BASH_END_BYTES {
            break;
        }
        remaining = left;
        start = i;
    }
    // Prefer a whole final line if it fits, but don't discard a clipped last
    // line merely because it has a terminating newline.
    let mut end = &text[start..];
    if start > 0 && text.as_bytes()[start - 1] != b'\n' {
        if let Some(i) = end.strip_suffix('\n').unwrap_or(end).find('\n') {
            remaining += escaped_bytes(&end[..=i]);
            end = &end[i + 1..];
        }
    }
    (end, budget - remaining)
}

struct BashStream {
    name: &'static str,
    end_name: &'static str,
    start: String,
    end: Option<String>,
    end_unavailable: bool,
    bytes: usize,
}

impl BashStream {
    fn end_overhead(&self) -> usize {
        // A comma, quoted member name, colon, and quotes around the value.
        self.end_name.len() + 6
    }

    fn fit(&self, share: usize) -> (&str, Option<&str>, u64, u64) {
        let original_end = self.end.as_deref().unwrap_or("");
        if self.bytes <= share {
            return (&self.start, self.end.as_deref(), 0, 0);
        }
        let mut start_source = self.start.as_str();
        let mut end = None;
        let mut end_cost = 0;
        if !self.end_unavailable {
            let end_source = self.end.as_deref().unwrap_or(start_source);
            let overhead = self.end_overhead();
            if let Some(budget) = share.checked_sub(overhead) {
                let (kept, bytes) = fit_end(end_source, budget / 2);
                // Even an empty end distinguishes an already split stream
                // from a whole one if another cut follows.
                end = Some(kept);
                end_cost = overhead + bytes;
                if self.end.is_none() {
                    start_source = &start_source[..start_source.len() - kept.len()];
                }
            } else {
                start_source = "";
            }
        }
        let start = fit_start(start_source, share - end_cost);
        let end_len = end.map_or(0, str::len);
        let (lost_start, lost_end) = if self.end.is_some() {
            (
                &self.start[start.len()..],
                &original_end[..original_end.len() - end_len],
            )
        } else {
            (&self.start[start.len()..self.start.len() - end_len], "")
        };
        (
            start,
            end,
            (lost_start.len() + lost_end.len()) as u64,
            newline_count(lost_start) + newline_count(lost_end),
        )
    }
}

fn cut_bash_detail(mut body: Value, limit: usize) -> Option<Value> {
    let mut streams = Vec::new();
    let mut omitted_bytes = body["omittedBytes"].as_u64().unwrap_or(0);
    let mut omitted_lines = body["omittedLines"].as_u64().unwrap_or(0);
    let object = body.as_object_mut()?;
    for (name, end_name, unavailable) in [
        ("stdout", "stdoutEnd", "stdoutEndUnavailable"),
        ("stderr", "stderrEnd", "stderrEndUnavailable"),
        ("pty", "ptyEnd", "ptyEndUnavailable"),
    ] {
        let Some(Value::String(start)) = object.get_mut(name) else {
            continue;
        };
        let start = std::mem::take(start);
        let end = object.remove(end_name).and_then(|v| match v {
            Value::String(text) => Some(text),
            _ => None,
        });
        let mut stream = BashStream {
            name,
            end_name,
            start,
            end,
            end_unavailable: object.contains_key(unavailable),
            bytes: 0,
        };
        stream.bytes = escaped_bytes(&stream.start)
            + stream
                .end
                .as_deref()
                .map_or(0, |end| stream.end_overhead() + escaped_bytes(end));
        streams.push(stream);
    }
    // Reserve room for the largest possible counts. Replacing these with the
    // actual counts will never grow the body after the output shares are set.
    let output = streams
        .iter()
        .flat_map(|s| [s.start.as_str(), s.end.as_deref().unwrap_or("")]);
    let (all_bytes, all_lines) = output
        .fold((omitted_bytes, omitted_lines), |(bytes, lines), text| {
            (bytes + text.len() as u64, lines + newline_count(text))
        });
    body["truncated"] = json!(true);
    if body.get("omittedItems").is_none() {
        body["omittedItems"] = json!(0);
    }
    body["omittedBytes"] = json!(all_bytes);
    body["omittedLines"] = json!(all_lines);
    let mut remaining = limit.checked_sub(size(&body))?;
    // Ascending demand lets small streams keep all their bytes before the
    // remaining budget is shared among the streams that need cutting.
    streams.sort_by_key(|s| s.bytes);
    let count = streams.len();
    for (i, stream) in streams.iter().enumerate() {
        let share = stream.bytes.min(remaining / (count - i));
        remaining -= share;
        let (start, end, bytes, lines) = stream.fit(share);
        body[stream.name] = json!(start);
        if let Some(end) = end {
            body[stream.end_name] = json!(end);
        }
        omitted_bytes += bytes;
        omitted_lines += lines;
    }
    body["omittedBytes"] = json!(omitted_bytes);
    body["omittedLines"] = json!(omitted_lines);
    (size(&body) <= limit).then_some(body)
}

/// Budget the escaped canonical document, including omission counters, not just
/// the unescaped text. Security omissions must be made before this size cut.
/// A producer that read only part of its output marks the body `truncated`
/// with the unread bytes in `omittedBytes`; the cut adds its own to those.
pub(crate) fn cut_detail(mut body: Value, limit: usize) -> Option<Value> {
    if size(&body) <= limit {
        return Some(body);
    }
    if body["schema"] == "aft/bash-detail/1" {
        return cut_bash_detail(body, limit);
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
    }
    (size(&body) <= limit).then_some(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_role_tool_display::{
        schema::{validate_completion, validate_detail, validate_record},
        validate_write, DisplayKind, DisplayWrite,
    };

    #[test]
    fn every_design_example_has_exact_jcs_bytes_and_validates() {
        let examples: Vec<Value> = serde_json::from_str(include_str!(
            "../../../../aft/tests/fixtures/tool_views/display-examples.json"
        ))
        .unwrap();
        assert_eq!(examples.len(), 32);
        let pin = crate::subc::tool_views::SHIPPED.keys().next().unwrap();
        for example in examples {
            let schema = if example["schema"] == "bash" {
                bash_schema()
            } else {
                files_schema()
            };
            let body = example["body"].as_object().unwrap();
            let kind = match example["kind"].as_str().unwrap() {
                "record" => {
                    validate_record(body, &schema).unwrap();
                    DisplayKind::Record
                }
                "completion" => {
                    validate_completion(body, &schema).unwrap();
                    DisplayKind::Completion
                }
                "detail" => {
                    validate_detail(body).unwrap();
                    DisplayKind::Detail
                }
                _ => unreachable!(),
            };
            let expected = example["jcs"].as_str().unwrap().as_bytes();
            assert_eq!(canonical_body(body).unwrap(), expected);
            let write = DisplayWrite::new(
                subc_protocol::Principal::Direct,
                "example",
                kind,
                pin,
                body.clone(),
            );
            assert_eq!(
                validate_write(&write, &super::super::outbox::ceilings()).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn extension_fields_are_typed_and_standard_fields_are_never_redeclared() {
        for schema in [bash_schema(), files_schema()] {
            schema.validate().unwrap();
        }
        assert_eq!(bash_schema().fields["target"], FieldKind::Code);
        assert_eq!(bash_schema().fields["taskId"], FieldKind::Id);
        assert!(cortexkit_role_tool_display::schema::validate_record(
            &object(json!({"durationMs":0,"outcome":"success","target":"raw,8c"})),
            &bash_schema()
        )
        .is_err());
    }

    #[test]
    fn detail_byte_limit_is_canonical_and_marks_every_cut() {
        let body = json!({"schema":"aft/bash-detail/1","revision":1,"phase":"foreground_finished","stdout":"\"é\n".repeat(300),"stderr":""});
        let exact = size(&body);
        assert_eq!(cut_detail(body.clone(), exact), Some(body.clone()));
        let cut = cut_detail(body.clone(), exact - 1).unwrap();
        assert!(size(&cut) <= exact - 1);
        assert_eq!(cut["truncated"], true);
        assert_eq!(cut["omittedItems"], 0);
        assert_stream_cut(&body, &cut, &[("stdout", "stdoutEnd")]);
        assert!(cut_detail(body, 2).is_none());
    }

    fn assert_stream_cut(before: &Value, after: &Value, names: &[(&str, &str)]) {
        let (mut omitted_bytes, mut omitted_lines) = (0, 0);
        for &(start, end) in names {
            let original = before[start].as_str().unwrap();
            let head = after[start].as_str().unwrap();
            let tail = after[end].as_str().unwrap();
            assert!(original.starts_with(head));
            assert!(original.ends_with(tail));
            assert!(tail.len() <= 64 * 1024);
            assert!(head.len() + tail.len() < original.len());
            let middle = &original[head.len()..original.len() - tail.len()];
            omitted_bytes += middle.len();
            omitted_lines += middle.matches('\n').count();
        }
        assert_eq!(after["omittedBytes"], omitted_bytes);
        assert_eq!(after["omittedLines"], omitted_lines);
    }

    #[test]
    fn bash_whole_48k_becomes_disjoint_line_aligned_ends() {
        let text = format!(
            "first sentinel\naa{}\nlast sentinel\n",
            "é\"\\\n".repeat(9824)
        );
        assert_eq!(text.len(), 48 * 1024);
        let full = json!({"schema":"aft/bash-detail/1", "pty":text});
        let cut = cut_detail(full.clone(), 16 * 1024).unwrap();
        assert!(size(&cut) <= 16 * 1024);
        assert!(cut["pty"].as_str().unwrap().starts_with("first sentinel\n"));
        assert!(cut["ptyEnd"].as_str().unwrap().ends_with("last sentinel\n"));
        let start = text.len() - cut["ptyEnd"].as_str().unwrap().len();
        assert_eq!(text.as_bytes()[start - 1], b'\n');
        assert_stream_cut(&full, &cut, &[("pty", "ptyEnd")]);
    }

    #[test]
    fn bash_single_line_cuts_utf8_and_omits_zero_lines() {
        let text = format!("FIRST{}LASTxxx", "🦀".repeat((48 * 1024 - 12) / 4));
        assert_eq!(text.len(), 48 * 1024);
        let full = json!({"schema":"aft/bash-detail/1", "stdout":text});
        let cut = cut_detail(full.clone(), 16 * 1024).unwrap();
        assert!(size(&cut) <= 16 * 1024);
        assert_eq!(cut["truncated"], true);
        assert_eq!(cut["omittedLines"], 0);
        assert!(cut["stdout"].as_str().unwrap().starts_with("FIRST🦀"));
        assert!(cut["stdoutEnd"].as_str().unwrap().ends_with("🦀LASTxxx"));
        assert_stream_cut(&full, &cut, &[("stdout", "stdoutEnd")]);
    }

    #[test]
    fn bash_shares_canonical_bytes_and_reassigns_small_streams_unused_share() {
        let header = json!({"schema":"aft/bash-detail/1", "stdout":"", "stderr":""});
        let (stdout, stderr) = ("\\".repeat(10000), "x".repeat(10000));
        let full = json!({"schema":"aft/bash-detail/1", "stdout":stdout, "stderr":stderr});
        let limit = 4096;
        let cut = cut_detail(full, limit).unwrap();
        let cost = |start, end| {
            let mut stream = header.clone();
            for name in [start, end] {
                stream[name] = cut[name].clone();
            }
            size(&stream) - size(&header)
        };
        assert!(cost("stdout", "stdoutEnd").abs_diff(cost("stderr", "stderrEnd")) <= 4);
        assert!(size(&cut) <= limit && size(&cut) >= limit - 8);

        let small = "short stderr\n".repeat(3);
        let full = json!({"schema":"aft/bash-detail/1", "stdout":stdout, "stderr":small});
        let redistributed = cut_detail(full, limit).unwrap();
        assert_eq!(redistributed["stderr"], small);
        assert!(redistributed.get("stderrEnd").is_none());
        assert!(redistributed["stdoutEnd"].as_str().unwrap().len() > 900);
        assert!(size(&redistributed) <= limit);
    }

    #[test]
    fn bash_does_not_make_an_end_from_a_prefix_whose_end_was_withheld() {
        let detail = json!({"schema":"aft/bash-detail/1", "stdout":"prefix\n".repeat(1024),
            "stdoutEndUnavailable":"not_retained", "stderr":"stderr\n".repeat(1024),
            "truncated":true, "omittedBytes":532, "omittedLines":29});
        let cut = cut_detail(detail, 4096).unwrap();
        assert!(cut.get("stdoutEnd").is_none());
        assert_eq!(cut["stdoutEndUnavailable"], "not_retained");
        assert!(cut["stderrEnd"].as_str().unwrap().ends_with("stderr\n"));
        assert!(cut["stdout"].as_str().unwrap().starts_with("prefix\n"));
    }

    #[test]
    fn files_cut_drops_content_before_entries_and_budgets_cut_metadata() {
        let body = json!({"schema":"aft/files-detail/1","revision":1,"files":[{"change":"modified","path":"src/huge.rs","diff":"x".repeat(4_000_000)}]});
        let cut = cut_detail(body, 3_145_728).unwrap();
        assert_eq!(
            cut,
            json!({"schema":"aft/files-detail/1","revision":1,"files":[{"change":"modified","path":"src/huge.rs","diffOmitted":true}],"truncated":true,"omittedItems":0,"omittedBytes":4_000_000})
        );
        let smaller = cut_detail(json!({"schema":"aft/files-detail/1","revision":1,"files":[{"change":"modified","path":"long-name".repeat(200),"diff":"abcd"}]}), 150).unwrap();
        assert_eq!(smaller["omittedItems"], 1);
        assert_eq!(smaller["omittedBytes"], 4);
        assert!(size(&smaller) <= 150);
    }

    #[test]
    fn files_cut_keeps_the_total_when_patch_failure_details_are_omitted() {
        let body = json!({
            "schema":"aft/files-detail/1", "revision":1, "files":[],
            "patchFailureCount":2,
            "patchFailures":[{"path":"one.txt","kind":"expected_lines"},
                {"path":"two.txt","hunks":[{"lines":[{"text":"x".repeat(1000)}]}]}],
        });
        let cut = cut_detail(body, 300).unwrap();
        assert_eq!(cut["patchFailureCount"], 2);
        assert_eq!(
            cut["patchFailures"],
            json!([{"path":"one.txt","kind":"expected_lines"}])
        );
        assert_eq!(cut["truncated"], true);
        assert_eq!(cut["omittedItems"], 1);
        assert_eq!(cut["omittedBytes"], 1007);
    }
}
