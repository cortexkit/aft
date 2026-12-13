use super::{diagnostics_unknown_causes, text_gaps};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};

const LIST_KEY: &str = "diagnostics_uncovered_files";

struct File<'a> {
    path: &'a str,
    gap_index: usize,
}

/// Scoped files sharing one cause for their missing diagnostics. The producer
/// and root can both be absent when no producer applies to the files at all.
struct UncoveredFileGroup<'a> {
    producer: Option<&'a str>,
    root: Option<&'a str>,
    reason: &'a str,
    files: Vec<File<'a>>,
}

/// Largest group first so a cut path list shows the dominant cause; ties and
/// files within a group are ordered by name so pagination is stable.
fn uncovered_file_groups(gaps: &[Value]) -> Vec<UncoveredFileGroup<'_>> {
    let mut groups = BTreeMap::<_, Vec<File<'_>>>::new();
    for (gap_index, gap) in gaps.iter().enumerate() {
        // A producer can report one failure with multiple affected paths instead
        // of a separate diagnostics gap for each path.
        if let Some(files) = gap.get("affected_files").and_then(Value::as_array) {
            groups
                .entry((
                    gap["root"].as_str(),
                    gap["producer"].as_str(),
                    gap["reason"].as_str().unwrap_or("unavailable"),
                ))
                .or_default()
                .extend(
                    files
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|path| File { path, gap_index }),
                );
        }
        if gap["kind"] != "uncovered_file" {
            continue;
        }
        let Some(path) = gap["file"].as_str() else {
            continue;
        };
        let source = gap.get("cause").unwrap_or(gap);
        let reason = source["reason"]
            .as_str()
            .or_else(|| gap["reason"].as_str())
            .unwrap_or("unavailable");
        groups
            .entry((source["root"].as_str(), source["producer"].as_str(), reason))
            .or_default()
            .push(File { path, gap_index });
    }
    let mut groups = groups
        .into_iter()
        .filter(|(_, files)| !files.is_empty())
        .map(|((root, producer, reason), mut files)| {
            files.sort_unstable_by_key(|file| (file.path, file.gap_index));
            UncoveredFileGroup {
                producer,
                root,
                reason,
                files,
            }
        })
        .collect::<Vec<_>>();
    groups.sort_by_key(|group| std::cmp::Reverse(group.files.len()));
    groups
}

pub(super) fn attach_diagnostic_coverage_page(
    payload: &Value,
    summary: &mut Value,
    details: &mut Map<String, Value>,
    top_k: usize,
    offset: usize,
) -> Option<Vec<Value>> {
    let gaps = payload["gaps"].as_array().filter(|gaps| !gaps.is_empty())?;
    let groups = uncovered_file_groups(gaps);
    if groups.is_empty() {
        return Some(gaps.clone());
    }
    summary["uncovered_file_groups"] = Value::Array(
        groups
            .iter()
            .map(|group| {
                serde_json::json!({
                    "producer": group.producer,
                    "root": group.root,
                    "reason": group.reason,
                    "files": group.files.len(),
                })
            })
            .collect(),
    );

    let total = groups.iter().map(|group| group.files.len()).sum();
    let mut paths_by_gap = HashMap::<_, Vec<_>>::new();
    let paths = groups
        .iter()
        .flat_map(|group| &group.files)
        .skip(offset)
        .take(top_k)
        .map(|file| {
            paths_by_gap
                .entry(file.gap_index)
                .or_default()
                .push(file.path);
            Value::from(file.path)
        })
        .collect::<Vec<_>>();
    let shown = paths.len();
    details.insert(LIST_KEY.into(), Value::Array(paths));
    crate::list_surfaces::inspect::attach_inspect_page_envelope(
        details, LIST_KEY, shown, total, offset,
    );
    if shown == total {
        return Some(gaps.clone());
    }

    // Finalization can rewrite the status after freshness checks. Keep the
    // exact, path-free gap summaries so it never counts only the current page.
    summary["gap_summary"] = serde_json::json!({
        "causes": diagnostics_unknown_causes(payload),
        "display": text_gaps::diagnostic_gap_summary(payload),
    });
    Some(
        gaps.iter()
            .enumerate()
            .filter_map(|(index, gap)| {
                let paths = paths_by_gap.get(&index);
                if gap["kind"] == "uncovered_file" && gap["file"].is_string() && paths.is_none() {
                    return None;
                }
                if let Some(fields) = gap
                    .as_object()
                    .filter(|fields| fields.contains_key("affected_files"))
                {
                    let mut gap = fields
                        .iter()
                        .filter(|(key, _)| key.as_str() != "affected_files")
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect::<Map<_, _>>();
                    gap.insert(
                        "affected_files".into(),
                        serde_json::json!(paths.into_iter().flatten().collect::<Vec<_>>()),
                    );
                    return Some(Value::Object(gap));
                }
                Some(gap.clone())
            })
            .collect(),
    )
}
