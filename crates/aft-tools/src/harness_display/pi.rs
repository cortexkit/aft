use super::{hashline, live_task, pi_diff, select};
use serde_json::{json, Map, Value};

pub(super) fn project(tool: &str, args: &Value, reply: &Value) -> Option<Value> {
    match tool {
        "bash" | "powershell" => Some(bash(reply)),
        "read" => read(reply),
        "edit" if hashline(args, reply) => Some(hashline_edit(reply)),
        "edit" | "write" => Some(Value::Object(mutation(reply))),
        "bash_status" | "grep" | "outline" | "aft_outline" | "zoom" | "aft_zoom" | "inspect"
        | "aft_inspect" => Some(reply.clone()),
        "search" | "aft_search" => Some(search(reply)),
        // Pi has no AFT override for glob or apply_patch.
        _ => None,
    }
}

fn read(reply: &Value) -> Option<Value> {
    let mut details = reply.as_object()?.clone();
    details.remove("raw_text");
    details.remove("hashline_raw_text");
    Some(Value::Object(details))
}

fn search(reply: &Value) -> Value {
    let mut details = reply.clone();
    if !details["text"].is_string() {
        details["text"] = json!("");
    }
    details
}

fn bash(reply: &Value) -> Value {
    let mut details = Map::new();
    select(reply, &[("task_id", "task_id")], &mut details);
    if !live_task(reply) {
        select(
            reply,
            &[
                ("exit_code", "exit_code"),
                ("duration_ms", "duration_ms"),
                ("truncated", "truncated"),
                ("output_path", "output_path"),
                ("_bash_changed_files", "_bash_changed_files"),
            ],
            &mut details,
        );
    }
    Value::Object(details)
}

fn mutation(reply: &Value) -> Map<String, Value> {
    let mut details = Map::new();
    let source = &reply["diff"];
    for key in ["additions", "deletions"] {
        details.insert(
            key.into(),
            source
                .get(key)
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or_else(|| json!(0)),
        );
    }
    select(
        reply,
        &[
            ("replacements", "replacements"),
            ("edits_applied", "editsApplied"),
            ("lsp_diagnostics", "diagnostics"),
            ("formatted", "formatted"),
            ("format_skipped_reason", "formatSkippedReason"),
        ],
        &mut details,
    );
    for (from, to) in [("rolled_back", "rolledBack"), ("no_op", "noOp")] {
        if reply[from] == true {
            details.insert(to.into(), json!(true));
        }
    }
    if source["truncated"] == true {
        details.insert("truncated".into(), json!(true));
    } else if let (Some(before), Some(after)) =
        (source["before"].as_str(), source["after"].as_str())
    {
        match pi_diff::from_contents(before, after) {
            Some((diff, first)) => {
                details.insert("diff".into(), json!(diff));
                if let Some(first) = first {
                    details.insert("firstChangedLine".into(), json!(first));
                }
            }
            None => {
                log::debug!("Pi mutation display diff exceeded its work budget");
                details.insert("truncated".into(), json!(true));
            }
        }
    }
    details
}

fn hashline_edit(reply: &Value) -> Value {
    let mut details = mutation(reply);
    details.remove("diff");
    details.remove("firstChangedLine");
    let mut files = Vec::new();
    let mut first = None;
    let (mut adds, mut dels) = (0u64, 0u64);
    for row in records(&reply["metadata"]["files"])
        .filter(|r| r.get("mutation_state").is_none() || r["mutation_state"] == "applied")
    {
        let (diff, line) = pi_diff::from_patch(row["patch"].as_str().unwrap_or_default());
        first = first.or(line);
        let additions = row["additions"].as_u64().unwrap_or(0);
        let deletions = row["deletions"].as_u64().unwrap_or(0);
        adds = adds.saturating_add(additions);
        dels = dels.saturating_add(deletions);
        let mut file = json!({"path": row["relativePath"].as_str().unwrap_or_default(), "additions": additions, "deletions": deletions});
        if let Some(source) = row["sourcePath"]
            .as_str()
            .or_else(|| row["movePath"].as_str())
        {
            file["sourcePath"] = json!(source);
        }
        if !diff.is_empty() {
            file["diff"] = json!(diff);
        }
        files.push(file);
    }
    if files.iter().any(|file| file["diff"].is_string()) {
        let diff = if files.len() == 1 {
            files[0]["diff"].as_str().unwrap_or_default().into()
        } else {
            files
                .iter()
                .map(file_section)
                .collect::<Vec<_>>()
                .join("\n")
        };
        details.insert("diff".into(), json!(diff));
    }
    if let Some(first) = first {
        details.insert("firstChangedLine".into(), json!(first));
    }
    details.insert("additions".into(), json!(adds));
    details.insert("deletions".into(), json!(dels));
    details.insert("files".into(), json!(files));
    details.insert(
        "classifications".into(),
        json!(records(&reply["classifications"]).collect::<Vec<_>>()),
    );
    if reply["diff_preview_omitted"] == true {
        details.insert("diffPreviewOmitted".into(), json!(true));
    }
    for key in ["complete", "partial"] {
        if reply[key].is_boolean() {
            details.insert(key.into(), reply[key].clone());
        }
    }
    if reply["stop_reason"].is_string() {
        details.insert("stop_reason".into(), reply["stop_reason"].clone());
    }
    if reply["partial"] == true {
        if let Some(output) = reply["output"].as_str() {
            details.insert(
                "partialSummary".into(),
                json!(output.split('\n').next().unwrap_or_default()),
            );
        }
    }
    Value::Object(details)
}

fn records(value: &Value) -> impl Iterator<Item = &Value> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter(|v| v.is_object())
}

fn file_section(file: &Value) -> String {
    let target = file["path"].as_str().unwrap_or_default();
    let name = match file["sourcePath"].as_str().filter(|s| !s.is_empty()) {
        Some(source) => format!("{source} → {target}"),
        None => target.into(),
    };
    let mut header = format!("{name} (+{}/-{})", file["additions"], file["deletions"]);
    if let Some(diff) = file["diff"].as_str() {
        header.push('\n');
        header.push_str(diff);
    }
    header
}
