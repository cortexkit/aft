use super::{hashline, live_task, pi_diff, select};
use serde_json::{json, Map, Value};

pub(super) fn project(tool: &str, args: &Value, reply: &Value) -> Option<Value> {
    match tool {
        "bash" | "powershell" => Some(bash(reply)),
        "read" => read(reply),
        "edit" if hashline(args, reply) => Some(hashline_edit(reply)),
        "edit" | "write" => Some(Value::Object(mutation(reply))),
        "search" | "aft_search" => Some(search(reply)),
        tool if passes_details(tool) => Some(reply.clone()),
        // Pi has no AFT override for glob or apply_patch.
        _ => None,
    }
}

pub(super) fn passes_details(tool: &str) -> bool {
    matches!(
        tool,
        "bash_status"
            | "bash_kill"
            | "bash_write"
            | "grep"
            | "outline"
            | "aft_outline"
            | "zoom"
            | "aft_zoom"
            | "inspect"
            | "aft_inspect"
            | "safety"
            | "callgraph"
            | "delete"
            | "move"
            | "conflicts"
            | "ast_search"
            | "ast_replace"
    )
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
    if !live_task(reply) {
        select(
            reply,
            &[
                ("exit_code", "exit_code"),
                ("duration_ms", "duration_ms"),
                ("truncated", "truncated"),
                ("output_path", "output_path"),
                ("task_id", "task_id"),
                ("_bash_changed_files", "_bash_changed_files"),
            ],
            &mut details,
        );
    } else {
        select(reply, &[("task_id", "task_id")], &mut details);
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
    if reply["document_edit"] == true {
        super::select_document_details(reply, &mut details);
        if let Some(patch) = reply.pointer("/metadata/diff").and_then(Value::as_str) {
            details.insert("diff".into(), json!(patch));
        }
    } else if source["truncated"] == true {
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
                tracing::debug!("the diff for Pi's card is left out: the change is too large");
                details.insert("truncated".into(), json!(true));
            }
        }
    }
    order(details, MUTATION_KEYS)
}

const MUTATION_KEYS: &[&str] = &[
    "diff",
    "firstChangedLine",
    "additions",
    "deletions",
    "replacements",
    "editsApplied",
    "diagnostics",
    "truncated",
    "rolledBack",
    "formatted",
    "formatSkippedReason",
    "noOp",
];

fn order(mut fields: Map<String, Value>, keys: &[&str]) -> Map<String, Value> {
    let mut ordered: Map<_, _> = keys
        .iter()
        .filter_map(|&key| Some((key.into(), fields.remove(key)?)))
        .collect();
    ordered.extend(fields);
    ordered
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
        files.push(Value::Object(order(
            file.as_object().cloned().unwrap_or_default(),
            &["path", "sourcePath", "diff", "additions", "deletions"],
        )));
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
    select(reply, &[("document_files", "document_files")], &mut details);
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
    let keys: Vec<_> = MUTATION_KEYS
        .iter()
        .copied()
        .chain([
            "diffPreviewOmitted",
            "files",
            "complete",
            "partial",
            "stop_reason",
            "classifications",
            "partialSummary",
        ])
        .collect();
    Value::Object(order(details, &keys))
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
