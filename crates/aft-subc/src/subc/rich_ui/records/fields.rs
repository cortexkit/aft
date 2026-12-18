use std::path::{Component, Path};

use cortexkit_role_tool_display::{schema::validate_project_path, FieldKind};
use serde_json::{json, Map, Value};

const OVERFLOW_ORDER: [&str; 4] = ["symbols", "query", "pattern", "description"];

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Target<'a> {
    Local(&'a Path),
    Url,
    Github,
}

/// A selector can be a plain string (for example `3-5`). Only the handler
/// knows whether that spelling is a GitHub selector or a local filename.
pub(super) fn classify_target(value: &str, github_selector: bool) -> Target<'_> {
    if github_selector
        || ["issue://", "pull://", "pr://"]
            .iter()
            .any(|prefix| value.starts_with(prefix))
    {
        return Target::Github;
    }
    let drive_letter =
        value.as_bytes().get(1) == Some(&b':') && value.as_bytes()[0].is_ascii_alphabetic();
    if !drive_letter && (value.contains("://") || url::Url::parse(value).is_ok()) {
        return Target::Url;
    }
    Target::Local(Path::new(value))
}

/// Convert an admitted path; do not resolve untrusted input or re-open files.
pub(super) fn project_relative(target: Target<'_>, root: &Path) -> Option<String> {
    let Target::Local(path) = target else {
        return None;
    };
    if path.as_os_str().is_empty() {
        return None;
    }
    let path = if path.is_absolute() {
        path.strip_prefix(root).ok()?
    } else {
        path
    };
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str()?),
            Component::CurDir => {}
            _ => return None,
        }
    }
    let path = if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    };
    validate_project_path(&path).then_some(path)
}

pub(super) fn label(value: &str) -> Option<&str> {
    FieldKind::Label
        .validate_scalar(&json!(value))
        .then_some(value)
}

type Body = Map<String, Value>;
type Leaving = Vec<(&'static str, Value)>;

/// Remove kind-invalid inputs before measuring the valid record. Return whole
/// values in detail priority order; callers with no detail just drop them.
/// Adds the task's masked command to a bash-tool record when it is one line a
/// label can hold and the record still fits; otherwise the record goes
/// without it. The command is never clipped or moved to the detail.
pub(super) fn insert_command(body: &mut Body, command: Option<String>) {
    let Some(command) = command.map(Value::String) else {
        return;
    };
    if !FieldKind::Label.validate_scalar(&command) {
        return;
    }
    body.insert("command".into(), command);
    if bytes(body) > super::super::outbox::ceilings().max_record_bytes as usize {
        body.remove("command");
    }
}

pub(super) fn fit_record(body: &mut Body) -> Leaving {
    let mut leaving = [None, None, None, None];
    for (index, field) in OVERFLOW_ORDER.iter().enumerate() {
        if body.get(*field).is_some_and(|value| {
            if *field == "symbols" {
                !value.is_array() || !FieldKind::Label.validate(value)
            } else {
                !FieldKind::Label.validate_scalar(value)
            }
        }) {
            let value = body.remove(*field).unwrap();
            if !(*field == "symbols" && value.as_array().is_some_and(Vec::is_empty)) {
                leaving[index] = Some(value);
            }
        }
    }
    let max = super::super::outbox::ceilings().max_record_bytes as usize;
    for (index, field) in OVERFLOW_ORDER.iter().enumerate() {
        if bytes(body) <= max {
            break;
        }
        if let Some(value) = body.remove(*field) {
            leaving[index] = Some(value);
        }
    }
    OVERFLOW_ORDER
        .into_iter()
        .zip(leaving)
        .filter_map(|(field, value)| value.map(|value| (field, value)))
        .collect()
}

fn bytes(body: &Body) -> usize {
    cortexkit_role_tool_display::canonical_body(body).map_or(usize::MAX, |v| v.len())
}

/// Call before collecting result entries. Reserve every omission marker before
/// moving any input, so an earlier value cannot consume a later marker's space.
/// Zoom can instead use `fit_record` alone to place symbols in target requests.
pub(super) fn move_record_fields(mut detail: Body, leaving: Leaving, limit: usize) -> Option<Body> {
    let mut moved = Vec::new();
    let mut omitted: Vec<_> = leaving.iter().map(|(field, _)| *field).collect();
    mark(&mut detail, "recordOmitted", &omitted);
    if bytes(&detail) > limit {
        return None;
    }
    for (field, value) in leaving {
        let index = omitted.iter().position(|name| *name == field).unwrap();
        omitted.remove(index);
        moved.push(field);
        mark(&mut detail, "recordMoved", &moved);
        mark(&mut detail, "recordOmitted", &omitted);
        detail.insert(field.into(), value);
        if bytes(&detail) > limit {
            detail.remove(field);
            moved.pop();
            omitted.insert(index, field);
            mark(&mut detail, "recordMoved", &moved);
            mark(&mut detail, "recordOmitted", &omitted);
        }
    }
    Some(detail)
}

fn mark(body: &mut Body, key: &str, names: &[&str]) {
    if names.is_empty() {
        body.remove(key);
    } else {
        body.insert(key.into(), json!(names));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_targets_and_selectors_are_never_project_paths() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        for (input, selector, target) in [
            ("https://example.test/a", false, Target::Url),
            ("file:///somewhere/a", false, Target::Url),
            ("issue://o/r/7", false, Target::Github),
            ("pull://o/r/7", false, Target::Github),
            ("pr://o/r/7/comments/2", false, Target::Github),
            ("3-5", true, Target::Github),
        ] {
            assert_eq!(classify_target(input, selector), target);
            assert_eq!(project_relative(target, root), None);
        }
        assert_eq!(
            project_relative(classify_target("3-5", false), root).as_deref(),
            Some("3-5")
        );
    }

    #[test]
    fn project_paths_are_relative_and_omit_outside_targets() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("project");
        for path in [root.join("src/lib.rs"), Path::new("src/lib.rs").to_owned()] {
            assert_eq!(
                project_relative(Target::Local(&path), &root).as_deref(),
                Some("src/lib.rs")
            );
        }
        for path in [
            parent.path().join("project-other/lib.rs"),
            root.join("../private"),
            "../private".into(),
            "".into(),
        ] {
            assert_eq!(project_relative(Target::Local(&path), &root), None);
        }
    }

    #[test]
    fn labels_use_display_kind_without_rewriting_callers_input() {
        let longest = "🦀".repeat(200);
        assert_eq!(label(&longest), Some(longest.as_str()));
        for invalid in [
            "",
            " leading",
            "trailing ",
            "one\ntwo",
            "a\u{200B}b",
            &"x".repeat(201),
        ] {
            assert_eq!(label(invalid), None, "{invalid:?}");
        }
        let mut body =
            crate::subc::rich_ui::records::object(json!({"pattern":" leading", "symbols":[]}));
        let leaving = fit_record(&mut body);
        assert!(body.is_empty());
        assert_eq!(leaving, vec![("pattern", json!(" leading"))]);
        let detail = move_record_fields(Body::new(), leaving, 128).unwrap();
        assert_eq!(
            Value::Object(detail),
            json!({"pattern":" leading", "recordMoved":["pattern"]})
        );
    }

    #[test]
    fn overflow_drops_whole_fields_in_order_and_keeps_identity() {
        let label = "🦀".repeat(200);
        let base = json!({"path":"s.rs", "taskId":"task", "targetCount":2,
            "symbols": [label.clone()], "query":label, "pattern":label, "description":label});
        // Make each prefix of the overflow order necessary without depending on
        // how many bytes the serializer spends on field names and punctuation.
        for n in 1..=4 {
            let mut record = super::super::object(base.clone());
            record.insert(
                "fixed".into(),
                json!("x".repeat(16384 - (4 - n) * 800 - 300)),
            );
            let leaving = fit_record(&mut record);
            assert_eq!(
                leaving.iter().map(|(field, _)| *field).collect::<Vec<_>>(),
                OVERFLOW_ORDER[..n]
            );
            assert!(bytes(&record) <= 16_384);
            assert_eq!(record["path"], "s.rs");
            assert_eq!(record["taskId"], "task");
            assert_eq!(record["targetCount"], 2);
            assert!(!record.contains_key("recordMoved"));
            assert!(!record.contains_key("recordOmitted"));
        }

        let mut record = super::super::object(json!({"path":"s.rs", "targetCount":2,
            "symbols":vec!["🦀".repeat(100); 64]}));
        let leaving = fit_record(&mut record);
        assert_eq!(leaving[0].0, "symbols");
        assert_eq!(leaving[0].1.as_array().unwrap().len(), 64);
        assert_eq!(
            Value::Object(record),
            json!({"path":"s.rs", "targetCount":2})
        );
    }

    #[test]
    fn detail_marks_oversize_input_omitted_but_keeps_later_inputs() {
        let leaving = vec![
            ("symbols", json!(["x".repeat(80)])),
            ("query", json!("needle")),
        ];
        let detail = move_record_fields(Body::new(), leaving, 80).unwrap();
        assert_eq!(
            Value::Object(detail),
            json!({"query":"needle", "recordMoved":["query"], "recordOmitted":["symbols"]})
        );
    }
}
