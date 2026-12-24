//! Inspect for parent folder sessions.
//!
//! The project-wide categories (dead code, unused exports, duplicates and the
//! other project-wide analyses) are read from each child's persisted inspect
//! aggregates through a read-only handle the worker opened once, then merged:
//! counts add up and item lists concatenate with parent-relative paths. A
//! child without a current aggregate is a named gap. The per-file categories
//! (diagnostics, metrics, todos) are computed by a session bound to the
//! repository itself, so the parent names them as gaps instead of starting
//! language servers or scanning children on the request path.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use super::super::inspect::{render_findings, summary_for, text_gaps};
use crate::context::AppContext;
use crate::inspect_category::InspectCategory;
use crate::protocol::{RawRequest, Response};

use crate::parent_search::query::{attach_gaps, Gaps};
use crate::parent_search::{display_relative, read, ParentSession};

/// Adds `child` into `merged`: numbers are summed, arrays concatenated (with
/// paths made parent-relative), and nested objects merged the same way.
pub(super) fn merge(merged: &mut Map<String, Value>, child: &Map<String, Value>, prefix: &Path) {
    for (key, value) in child {
        match (merged.get_mut(key), value) {
            (Some(Value::Number(total)), Value::Number(add)) => {
                if let (Some(left), Some(right)) = (total.as_u64(), add.as_u64()) {
                    *total = (left + right).into();
                } else if let (Some(left), Some(right)) = (total.as_f64(), add.as_f64()) {
                    if let Some(sum) = serde_json::Number::from_f64(left + right) {
                        *total = sum;
                    }
                }
            }
            (Some(Value::Array(items)), Value::Array(add)) => {
                items.extend(add.iter().cloned().map(|mut item| {
                    prefix_value(&mut item, prefix);
                    item
                }));
            }
            (Some(Value::Object(inner)), Value::Object(add)) => merge(inner, add, prefix),
            (Some(Value::Bool(flag)), Value::Bool(add)) => *flag |= add,
            (Some(_), _) => {}
            (None, value) => {
                let mut value = value.clone();
                prefix_value(&mut value, prefix);
                merged.insert(key.clone(), value);
            }
        }
    }
}

/// Makes checkout-relative `file`/`path` strings parent-relative.
fn prefix_value(value: &mut Value, prefix: &Path) {
    match value {
        Value::Object(object) => {
            for (key, value) in object.iter_mut() {
                match value {
                    Value::String(text) if matches!(key.as_str(), "file" | "path") => {
                        if !Path::new(text.as_str()).is_absolute() {
                            *text = prefix
                                .join(text.as_str())
                                .to_string_lossy()
                                .replace('\\', "/");
                        }
                    }
                    other => prefix_value(other, prefix),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| prefix_value(item, prefix)),
        _ => {}
    }
}

fn requested_categories(req: &RawRequest) -> Vec<InspectCategory> {
    let named = match req.params.get("sections") {
        Some(Value::String(name)) => vec![name.clone()],
        Some(Value::Array(names)) => names
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    };
    let active = InspectCategory::active();
    if named.is_empty() || named.iter().any(|name| name == "all") {
        return active.to_vec();
    }
    active
        .iter()
        .copied()
        .filter(|category| named.iter().any(|name| name == category.as_str()))
        .collect()
}

fn requested_scopes(
    req: &RawRequest,
    ctx: &AppContext,
    session: &ParentSession,
) -> Result<Vec<PathBuf>, Response> {
    let raw = match req.params.get("scope") {
        Some(Value::String(path)) => vec![path.clone()],
        Some(Value::Array(paths)) => paths
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => return Ok(vec![session.root().to_path_buf()]),
    };
    raw.iter()
        .map(|path| {
            let validated = ctx.validate_read_path(&req.id, req.session(), Path::new(path))?;
            let absolute = if validated.is_relative() {
                session.root().join(validated)
            } else {
                validated
            };
            Ok(std::fs::canonicalize(&absolute).unwrap_or(absolute))
        })
        .collect()
}

fn no_category_result(value: &Value) -> bool {
    value["callgraph_available"] == false
        || value["unavailable"] == true
        || value["not_computed"] == true
        || value["status"] == "pending"
}

pub(super) fn answer(req: &RawRequest, ctx: &AppContext, session: &ParentSession) -> Response {
    let scopes = match requested_scopes(req, ctx, session) {
        Ok(scopes) => scopes,
        Err(response) => return response,
    };
    let categories = requested_categories(req);
    let config = ctx.config();
    let mut gaps = Gaps::default();
    let mut summary = Map::new();
    let mut complexity_cutoffs = BTreeSet::new();
    for category in &categories {
        summary.insert(
            category.as_str().into(),
            if config.inspect.category_enabled(*category) {
                Value::Object(Map::new())
            } else {
                json!({"off":true,"complete":true})
            },
        );
    }
    let coverage = session.coverage();
    let children = session
        .children()
        .into_iter()
        .filter(|child| {
            scopes
                .iter()
                .any(|scope| child.root.starts_with(scope) || scope.starts_with(&child.root))
        })
        .filter(|child| !crate::context::confinement::read_deny::leaves_out(&child.root))
        .collect::<Vec<_>>();
    for child in &children {
        let cache = read(&child.inspect).clone();
        // The stored results cover every file; this call may not name them all.
        let readable = crate::inspect::JobScope::for_project(child.root.clone()).without_denied();
        for category in &categories {
            if !config.inspect.category_enabled(*category) {
                continue;
            }
            if !category.is_tier2() {
                gaps.push(
                    "parent_inspect_category",
                    child.display(),
                    format!(
                        "{}: computed only by a session opened in this repository",
                        category.as_str()
                    ),
                );
                continue;
            }
            let aggregate = cache
                .as_ref()
                .map(|cache| cache.project_aggregate(*category, &config));
            match aggregate {
                Some(Ok(Some(mut payload @ Value::Object(_))))
                    if payload.as_object().is_some_and(|fields| !fields.is_empty()) =>
                {
                    let no_result = no_category_result(&payload);
                    let mut capped = false;
                    if !no_result && !readable.is_project_wide() {
                        // The stored result names only the first items, so
                        // the ones past them can't be judged and counted.
                        capped = payload["count"].as_u64()
                            > payload["items"].as_array().map(|items| items.len() as u64);
                        payload = crate::inspect::filter_payload_for_scope(payload, &readable);
                    }
                    let incomplete = no_result
                        || capped
                        || payload["complete"] == false
                        || payload["gaps"]
                            .as_array()
                            .is_some_and(|gaps| !gaps.is_empty());
                    // Report gaps before merging: a complete peer must not hide
                    // an unchecked category in another repository.
                    if incomplete {
                        let (kind, reason) = if no_result {
                            (
                                "parent_child_unavailable",
                                "no current inspect results for this repository yet",
                            )
                        } else {
                            (
                                "parent_inspect_category",
                                "inspect results do not cover the whole repository",
                            )
                        };
                        gaps.push(
                            kind,
                            child.display(),
                            format!("{}: {reason}", category.as_str()),
                        );
                    }
                    if let Some(Value::Object(merged)) = summary.get_mut(category.as_str()) {
                        let payload = payload.as_object_mut().unwrap();
                        match category {
                            InspectCategory::Complexity => {
                                let threshold = payload.remove("threshold");
                                if !no_result {
                                    complexity_cutoffs.insert(
                                        threshold.and_then(|value| value.as_u64()).unwrap_or(10),
                                    );
                                }
                            }
                            InspectCategory::Cycles => {
                                if let Some(largest) =
                                    payload.remove("largest").and_then(|value| value.as_u64())
                                {
                                    let previous =
                                        merged.get("largest").and_then(Value::as_u64).unwrap_or(0);
                                    merged.insert("largest".into(), previous.max(largest).into());
                                }
                            }
                            _ => {}
                        }
                        let incomplete =
                            incomplete || merged.get("complete") == Some(&Value::Bool(false));
                        merge(merged, payload, &child.relative);
                        if incomplete {
                            merged.insert("complete".into(), false.into());
                        }
                    }
                }
                Some(Err(error)) => gaps.push(
                    "parent_child_unavailable",
                    child.display(),
                    format!("{}: inspect results unreadable: {error}", category.as_str()),
                ),
                _ => gaps.push(
                    "parent_child_unavailable",
                    child.display(),
                    format!(
                        "{}: no current inspect results for this repository yet",
                        category.as_str()
                    ),
                ),
            }
        }
    }
    for scope in &scopes {
        gaps.scope(&coverage, scope);
    }
    if !complexity_cutoffs.is_empty() {
        summary.get_mut("complexity").unwrap()["threshold"] = if complexity_cutoffs.len() == 1 {
            json!(complexity_cutoffs.first())
        } else {
            Value::Null
        };
    }
    let mut lines = vec![format!(
        "Parent folder {}: {} repositories in scope.",
        display_relative(session.root(), session.root()),
        children.len()
    )];
    let findings = summary
        .iter()
        .filter_map(|(name, merged)| {
            let category = name.parse::<InspectCategory>().ok()?;
            let fields = merged.as_object()?;
            if fields.is_empty()
                || merged["off"] == true
                || merged["callgraph_available"] == false
                || (merged["count"].is_null() && no_category_result(merged))
            {
                return None;
            }
            let mut finding = summary_for(category, merged);
            if category == InspectCategory::Complexity && complexity_cutoffs.len() > 1 {
                finding["thresholds"] = json!(complexity_cutoffs);
                finding["worst"] = Value::Null;
            }
            Some((name.clone(), finding))
        })
        .collect::<Map<_, _>>();
    // Include the cycle summary, but not the individual cycles.
    let details = Map::from_iter([("cycles".into(), Value::Null)]);
    render_findings(&mut lines, &findings, &details, false);
    let gaps = gaps.into_values();
    let mut text_gaps = parent_gaps(&gaps);
    text_gaps.extend(
        summary
            .iter()
            .filter(|(_, merged)| merged["off"] == true)
            .map(|(category, _)| text_gaps::Gap::off(category)),
    );
    let text = text_gaps::render(lines, text_gaps);
    let mut body = json!({
        "summary": summary,
        "scope_roots": scopes
            .iter()
            .map(|scope| display_relative(session.root(), scope))
            .collect::<Vec<_>>(),
        "complete": true,
    });
    attach_gaps(&mut body, gaps);
    body["text"] = Value::String(text);
    Response::success(&req.id, body)
}

fn parent_gaps(gaps: &[Value]) -> Vec<text_gaps::Gap> {
    let mut grouped = BTreeMap::<_, BTreeSet<_>>::new();
    let mut rendered = Vec::new();
    for gap in gaps {
        let repo = gap["path"].as_str().unwrap_or(".");
        let reason = gap["reason"].as_str().unwrap_or_default();
        let kind = gap["kind"].as_str().unwrap_or_default();
        match (kind, reason.split_once(':')) {
            ("parent_inspect_category" | "parent_child_unavailable", Some((name, _))) => {
                grouped.entry((kind, name)).or_default().insert(repo);
            }
            _ => rendered.push(text_gaps::Gap::missing_result(format!("{repo}: {reason}"))),
        }
    }
    rendered.extend(grouped.into_iter().map(|((kind, name), repos)| {
        let repos = repos.into_iter().collect::<Vec<_>>();
        let category = text_gaps::label(name);
        let subject = text_gaps::joined(&repos, "and");
        let line = match (kind, repos.len()) {
            ("parent_child_unavailable", _) => format!("{category}: no result for {subject}."),
            (_, 1) => {
                format!("{category}: not checked in {subject}; open that repository to check it.")
            }
            _ => format!(
                "{category}: not checked in {subject}; open those repositories to check it."
            ),
        };
        if name == "diagnostics" {
            text_gaps::Gap::diagnostics(line)
        } else {
            text_gaps::Gap::missing_result(line)
        }
    }));
    rendered
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    #[test]
    fn parent_inspect_explains_missing_results_after_findings() {
        use super::{parent_gaps, text_gaps};
        use serde_json::json;

        let gaps = [
            json!({"kind":"parent_child_unavailable", "path":"app", "reason":"dead_code: inspect results unreadable: error opening store"}),
            json!({"kind":"parent_inspect_category", "path":"app", "reason":"diagnostics: computed only by a session opened in this repository"}),
        ];
        let mut gaps = parent_gaps(&gaps);
        gaps.push(text_gaps::Gap::off("duplicates"));
        let text = text_gaps::render(vec!["Dead code: 2".into()], gaps);
        assert_eq!(text, concat!(
            "PARTIAL: Diagnostics: not checked in app; open that repository to check it. 1 more gap at the end.\n\n",
            "Dead code: 2\n\nNot checked:\n",
            "- Diagnostics: not checked in app; open that repository to check it.\n",
            "- Dead code: no result for app.\n",
            "- Duplicates: off for this project."
        ));
    }

    #[test]
    fn inspect_merge_sums_counts_and_prefixes_item_paths() {
        let mut merged = serde_json::Map::new();
        let first =
            serde_json::json!({"count": 2, "items": [{"file": "src/a.rs"}], "partial": false});
        let second =
            serde_json::json!({"count": 3, "items": [{"file": "lib/b.rs"}], "partial": true});
        super::merge(&mut merged, first.as_object().unwrap(), Path::new("alpha"));
        super::merge(&mut merged, second.as_object().unwrap(), Path::new("beta"));
        assert_eq!(
            serde_json::Value::Object(merged),
            serde_json::json!({
                "count": 5,
                "items": [{"file": "alpha/src/a.rs"}, {"file": "beta/lib/b.rs"}],
                "partial": true,
            })
        );
    }
}
