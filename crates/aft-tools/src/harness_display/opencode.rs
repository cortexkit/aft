use super::{hashline, live_task, opencode_diff, select};
use serde_json::{json, Map, Value};

pub(super) fn project(tool: &str, args: &Value, reply: &Value, root: &str) -> Option<Value> {
    match tool {
        "bash" | "powershell" => Some(bash(args, reply)),
        "read" => read(args, reply, root),
        "write" => mutation(args, reply, root, true),
        "edit" if hashline(args, reply) => Some(hashline_edit(reply, root)),
        "edit" => mutation(args, reply, root, false),
        "apply_patch" | "patch" => Some(patch(reply)),
        "grep" => Some(matches(
            reply,
            "matches",
            "matches",
            &["total_matches", "rendered_matches"],
        )),
        "glob" => Some(matches(reply, "files", "count", &["total"])),
        "zoom" | "aft_zoom" => zoom(args),
        _ => None,
    }
}

fn bash(args: &Value, reply: &Value) -> Value {
    let command = args["command"].as_str().unwrap_or_default();
    let collapsed = command
        .split(js_whitespace)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let shortened = if collapsed.encode_utf16().count() > 80 {
        format!("{}...", prefix_utf16(&collapsed, 77))
    } else {
        collapsed
    };
    let mut metadata = Map::new();
    select(args, &[("description", "description")], &mut metadata);
    let output = reply["output"].as_str().unwrap_or_default();
    if live_task(reply) {
        metadata.insert("output".into(), json!(output));
        metadata.insert("status".into(), json!("running"));
        metadata.insert("taskId".into(), reply["task_id"].clone());
    } else {
        metadata.insert("output".into(), json!(suffix_utf16(output, 30 * 1024)));
        select(reply, &[("exit_code", "exit")], &mut metadata);
        if let Some(truncated) = reply["truncated"]
            .as_bool()
            .map(Value::Bool)
            .or_else(|| reply.get("output_truncated").cloned())
        {
            metadata.insert("truncated".into(), truncated);
        }
        if let Some(path) = reply["output_path"].as_str().filter(|s| !s.is_empty()) {
            metadata.insert("outputPath".into(), json!(path));
        }
        select(
            reply,
            &[("_bash_changed_files", "_bash_changed_files")],
            &mut metadata,
        );
    }
    with_title(metadata, args["description"].as_str().unwrap_or(&shortened))
}

fn js_whitespace(c: char) -> bool {
    matches!(c, '\t'..='\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

fn prefix_utf16(text: &str, limit: usize) -> &str {
    let mut units = 0;
    for (byte, ch) in text.char_indices() {
        units += ch.len_utf16();
        if units > limit {
            return &text[..byte];
        }
    }
    text
}

fn suffix_utf16(text: &str, limit: usize) -> &str {
    let mut units = 0;
    for (byte, ch) in text.char_indices().rev() {
        units += ch.len_utf16();
        if units > limit {
            return &text[byte + ch.len_utf8()..];
        }
    }
    text
}

fn with_title(mut metadata: Map<String, Value>, title: &str) -> Value {
    if !title.is_empty() {
        metadata.insert("title".into(), json!(title));
    }
    Value::Object(metadata)
}

fn read(args: &Value, reply: &Value, root: &str) -> Option<Value> {
    let name = path_arg(args)?;
    let file = absolute(name, root);
    let relative = relative(&file, root);
    let title = if relative.is_empty() { name } else { &relative };
    let mut metadata = Map::new();
    if let Some(attachments) = reply["attachments"].as_array() {
        if attachments
            .iter()
            .any(|a| a["mime"].is_string() && a["data"].is_string())
        {
            let first = &attachments[0];
            let mime = first["mime"].as_str().unwrap_or_default();
            select(reply, &[("text", "preview")], &mut metadata);
            metadata.insert("filepath".into(), json!(file));
            metadata.insert("title".into(), json!(title));
            metadata.insert(
                "isImage".into(),
                json!(first["kind"] == "image" || mime.starts_with("image/")),
            );
            metadata.insert(
                "isPdf".into(),
                json!(first["kind"] == "pdf" || mime == "application/pdf"),
            );
        }
    }
    Some(with_title(metadata, title))
}

fn mutation(args: &Value, reply: &Value, root: &str, write: bool) -> Option<Value> {
    let name = path_arg(args)?;
    let diff = reply.get("diff").filter(|d| d.is_object())?;
    let file = absolute(name, root);
    let patch = if reply["document_edit"] == true {
        reply
            .pointer("/metadata/diff")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into()
    } else if diff["truncated"] == true {
        reply["preview_diff"].as_str().unwrap_or_default().into()
    } else {
        let before = diff["before"].as_str().unwrap_or_default();
        let after = diff["after"]
            .as_str()
            .or_else(|| write.then(|| args["content"].as_str()).flatten())
            .unwrap_or_default();
        opencode_diff::unified(&file, before, after)
    };
    let mut metadata = Map::new();
    super::select_document_details(reply, &mut metadata);
    metadata.insert("diff".into(), json!(patch));
    if !patch.is_empty() {
        let counts = |key| {
            diff.get(key)
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or_else(|| json!(0))
        };
        let row = json!({"file": file, "patch": patch, "additions": counts("additions"), "deletions": counts("deletions")});
        let mut status_row = row.clone();
        status_row["status"] = json!(if reply["created"] == true {
            "added"
        } else {
            "modified"
        });
        metadata.insert("filediff".into(), row);
        metadata.insert("files".into(), json!([status_row]));
    }
    metadata.insert("diagnostics".into(), json!({}));
    Some(with_title(metadata, &relative(&file, root)))
}

fn hashline_edit(reply: &Value, root: &str) -> Value {
    let mut metadata = reply["metadata"].as_object().cloned().unwrap_or_default();
    select(
        reply,
        &[("document_files", "document_files")],
        &mut metadata,
    );
    if let Some(entries) = reply["metadata"].as_array() {
        metadata.extend(
            entries
                .iter()
                .enumerate()
                .map(|(i, v)| (i.to_string(), v.clone())),
        );
    }
    let title = reply["filePath"].as_str().map_or_else(
        || "edit".into(),
        |path| relative(&absolute(path, root), root),
    );
    with_title(metadata, &title)
}

fn patch(reply: &Value) -> Value {
    let meta = &reply["metadata"];
    let files = meta["files"]
        .as_array()
        .into_iter()
        .flatten()
        .cloned()
        .map(|mut row| {
            if row.is_object() {
                let name = ["file", "filePath", "relativePath"]
                    .into_iter()
                    .find_map(|k| row[k].as_str());
                if let Some(name) = name {
                    row["file"] = json!(name);
                }
                row["status"] = json!(match row["type"].as_str() {
                    Some("add" | "added") => "added",
                    Some("delete" | "deleted") => "deleted",
                    _ => "modified",
                });
            }
            row
        })
        .collect::<Vec<_>>();
    let mut metadata = Map::new();
    metadata.insert(
        "diff".into(),
        json!(meta["diff"].as_str().unwrap_or_default()),
    );
    metadata.insert("files".into(), json!(files));
    with_title(metadata, reply["title"].as_str().unwrap_or_default())
}

fn matches(reply: &Value, array: &str, count: &str, numbers: &[&str]) -> Value {
    let mut metadata = Map::new();
    metadata.insert(
        count.into(),
        json!(reply[array].as_array().map_or(0, Vec::len)),
    );
    for &key in numbers {
        if reply[key].is_number() {
            metadata.insert(key.into(), reply[key].clone());
        }
    }
    for key in ["complete", "truncated"] {
        if reply[key].is_boolean() {
            metadata.insert(key.into(), reply[key].clone());
        }
    }
    Value::Object(metadata)
}

fn zoom(args: &Value) -> Option<Value> {
    let batch = args["batch"].as_array()?;
    let title = if let [entry] = batch.as_slice() {
        let symbols = if let Some(symbols) = entry["symbols"].as_array() {
            symbols
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        } else {
            entry["symbols"].as_str()?.into()
        };
        format!("{}#{symbols}", entry["target"].as_str()?)
    } else {
        format!("{} locations", batch.len())
    };
    // Struct field order matches what the plugin's tool schema produces before
    // JSON.stringify; a serde_json map may put `symbols` first.
    #[derive(serde::Serialize)]
    struct Entry<'a> {
        target: &'a Value,
        symbols: &'a Value,
    }
    let batch: Vec<_> = batch
        .iter()
        .map(|entry| Entry {
            target: &entry["target"],
            symbols: &entry["symbols"],
        })
        .collect();
    let mut metadata = Map::new();
    metadata.insert("title".into(), json!(title));
    metadata.insert("batch".into(), json!(serde_json::to_string(&batch).ok()?));
    select(args, &[("ref", "ref")], &mut metadata);
    if let Some(n) = args["contextLines"]
        .as_u64()
        .or_else(|| args["contextLines"].as_str()?.parse().ok())
    {
        metadata.insert("contextLines".into(), json!(n));
    }
    if args["callgraph"] == true || args["callgraph"] == "true" {
        metadata.insert("callgraph".into(), json!(true));
    }
    Some(Value::Object(metadata))
}

fn path_arg(args: &Value) -> Option<&str> {
    args["path"].as_str().or_else(|| args["filePath"].as_str())
}

fn win(path: &str) -> bool {
    path.as_bytes().get(1) == Some(&b':') || path.starts_with("\\\\")
}

fn is_sep(c: char, windows: bool) -> bool {
    c == '/' || (windows && c == '\\')
}

fn absolute(path: &str, root: &str) -> String {
    let decoded = crate::subc_translate::decode_file_url(path);
    let path = decoded.as_deref().unwrap_or(path);
    let windows = win(root);
    if path.starts_with(|c| is_sep(c, windows)) || (windows && win(path)) {
        return path.into();
    }
    let sep = if windows { "\\" } else { "/" };
    let path = format!("{root}{sep}{path}");
    let components = components(&path, windows).join(sep);
    if windows {
        components
    } else {
        format!("/{components}")
    }
}

fn components(path: &str, windows: bool) -> Vec<&str> {
    let mut parts = Vec::new();
    for part in path.split(|c| is_sep(c, windows)) {
        match part {
            "" | "." => {}
            ".." => {
                if parts.len() > usize::from(windows && win(path)) {
                    parts.pop();
                }
            }
            _ => parts.push(part),
        }
    }
    parts
}

fn relative(path: &str, root: &str) -> String {
    let windows = win(root);
    let a = components(root, windows);
    let b = components(path, windows);
    let matched = a
        .iter()
        .zip(&b)
        .take_while(|(a, b)| {
            if windows {
                a.eq_ignore_ascii_case(b)
            } else {
                a == b
            }
        })
        .count();
    if windows && matched == 0 {
        return path.into();
    }
    std::iter::repeat_n("..", a.len() - matched)
        .chain(b[matched..].iter().copied())
        .collect::<Vec<_>>()
        .join(if windows { "\\" } else { "/" })
}
