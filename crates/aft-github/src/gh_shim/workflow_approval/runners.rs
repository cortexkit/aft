use super::{children, field, mapping, rename_guard, Mapping};
use std::collections::BTreeSet;
use tree_sitter::Node;

// Standard images documented by GitHub (not custom or larger-runner labels):
// https://docs.github.com/en/actions/reference/runners/github-hosted-runners#standard-github-hosted-runners-for-public-repositories
const HOSTED_LABELS: &[&str] = &[
    "ubuntu-latest",
    "ubuntu-24.04",
    "ubuntu-24.04-arm",
    "ubuntu-22.04",
    "windows-latest",
    "windows-2025",
    "windows-2022",
    "windows-11-arm",
    "macos-latest",
    "macos-26",
    "macos-26-intel",
    "macos-15",
];

// Each position is required; any of its alternatives can fill that position.
pub(super) type Labels = BTreeSet<BTreeSet<String>>;

pub(super) fn check(
    job: &str,
    runs_on: Node<'_>,
    definition: &Mapping<'_>,
    source: &str,
) -> Result<Labels, String> {
    let uninspectable = || format!("job {job:?} does not specify an inspectable runs-on");
    let mut spec = rename_guard::yaml_payload(runs_on).map_err(|_| uninspectable())?;
    if matches!(spec.kind(), "block_mapping" | "flow_mapping") {
        let options = mapping(spec, source).map_err(|_| uninspectable())?;
        if options
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case("group"))
        {
            return Err(format!(
                "job {job:?} uses a runner group; its runner cannot be verified"
            ));
        }
        if options.len() != 1 {
            return Err(uninspectable());
        }
        let labels = field(&options, "labels").ok_or_else(uninspectable)?;
        spec = rename_guard::yaml_payload(labels).map_err(|_| uninspectable())?;
    }
    let labels = if matches!(spec.kind(), "block_sequence" | "flow_sequence") {
        children(spec)
    } else {
        vec![spec]
    };
    if labels.is_empty() {
        return Err(uninspectable());
    }
    let mut requirements = Labels::new();
    for label in labels {
        let label = rename_guard::yaml_scalar(label, source).map_err(|_| uninspectable())?;
        let values = if label.contains("${{") {
            expression_values(&label, definition, source).ok_or_else(|| {
                format!("job {job:?} uses an expression in runs-on whose values cannot be verified")
            })?
        } else {
            vec![label]
        };
        for value in &values {
            check_label(job, value)?;
        }
        requirements.insert(values.into_iter().collect());
    }
    Ok(requirements)
}

fn check_label(job: &str, label: &str) -> Result<(), String> {
    if label.eq_ignore_ascii_case("self-hosted") {
        return Err(format!(
            "job {job:?} runs on {label:?}; approving would run the fork's code on our own machine"
        ));
    }
    if !HOSTED_LABELS.contains(&label) {
        return Err(format!(
            "job {job:?} uses unknown runner label {label:?}; its runner cannot be verified"
        ));
    }
    Ok(())
}

fn expression_values(label: &str, definition: &Mapping<'_>, source: &str) -> Option<Vec<String>> {
    let expression = label.strip_prefix("${{")?.strip_suffix("}}")?.trim();
    if let Some(literal) = expression_literal(expression) {
        return Some(vec![literal.to_owned()]);
    }
    if let Some(axis) = property(expression, "matrix.") {
        return matrix_values(axis, definition, source);
    }
    // Restrict short-circuit evaluation to one input and two string literals.
    // The input only selects a branch; it can never supply the resulting label.
    let (condition, branches) = expression.split_once("&&")?;
    property(condition.trim(), "inputs.")?;
    let (left, right) = branches.split_once("||")?;
    Some(vec![
        expression_literal(left.trim())?.to_owned(),
        expression_literal(right.trim())?.to_owned(),
    ])
}

fn expression_literal(expression: &str) -> Option<&str> {
    let literal = expression.strip_prefix('\'')?.strip_suffix('\'')?;
    (!literal.is_empty() && !literal.contains('\'')).then_some(literal)
}

fn property<'a>(expression: &'a str, context: &str) -> Option<&'a str> {
    let name = expression.strip_prefix(context)?;
    let (first, rest) = name.as_bytes().split_first()?;
    ((first.is_ascii_alphabetic() || *first == b'_')
        && rest
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(byte)))
    .then_some(name)
}

fn matrix_values(axis: &str, definition: &Mapping<'_>, source: &str) -> Option<Vec<String>> {
    if axis.eq_ignore_ascii_case("include") || axis.eq_ignore_ascii_case("exclude") {
        return None;
    }
    let strategy = mapping(field(definition, "strategy")?, source).ok()?;
    let matrix = mapping(field(&strategy, "matrix")?, source).ok()?;
    let values = sequence(field(&matrix, axis)?)?;
    if values.is_empty() {
        return None;
    }
    let mut values = values
        .into_iter()
        .map(|value| rename_guard::yaml_scalar(value, source).ok())
        .collect::<Option<Vec<_>>>()?;
    // Include can add rows that were not in the original matrix. Exclude only
    // removes rows, so it cannot add another runner label.
    if let Some((_, include)) = matrix
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("include"))
    {
        for row in sequence((*include)?)? {
            let row = mapping(row, source).ok()?;
            values.push(rename_guard::yaml_scalar(field(&row, axis)?, source).ok()?);
        }
    }
    Some(values)
}

fn sequence(node: Node<'_>) -> Option<Vec<Node<'_>>> {
    let node = rename_guard::yaml_payload(node).ok()?;
    matches!(node.kind(), "block_sequence" | "flow_sequence").then(|| children(node))
}
