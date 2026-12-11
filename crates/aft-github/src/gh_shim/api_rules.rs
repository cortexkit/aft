use super::{
    command_head, ApiRule, MERGE_ASYNC_PATH_GLOB, PRIVATE_REPORTING_PATH_GLOB, PULL_EDIT_METHOD,
    PULL_EDIT_PATH_GLOB, REVIEW_REPLY_PATH_GLOB, STACK_ADD_PATH_GLOB, STACK_CREATE_PATH_GLOB,
    STACK_UNSTACK_PATH_GLOB,
};
use std::ffi::OsString;

pub(super) fn api_rule_matches_path(rule: &ApiRule, path: &str) -> bool {
    if matches!(
        rule.path_glob.as_str(),
        PRIVATE_REPORTING_PATH_GLOB
            | REVIEW_REPLY_PATH_GLOB
            | PULL_EDIT_PATH_GLOB
            | STACK_CREATE_PATH_GLOB
            | STACK_ADD_PATH_GLOB
            | STACK_UNSTACK_PATH_GLOB
            | MERGE_ASYNC_PATH_GLOB
            | super::workflow_approval::PATH_GLOB
            | super::environment_admin::PUT_GLOB
            | super::environment_admin::POLICY_GLOB
    ) {
        // glob's `*` can span slashes. These reviewed endpoints need each `*`
        // to match one path segment, not a subtree.
        return matches_segment_glob(&rule.path_glob, path);
    }
    glob::Pattern::new(&rule.path_glob).is_ok_and(|pattern| pattern.matches(path))
}

fn matches_segment_glob(pattern: &str, path: &str) -> bool {
    let pattern = pattern.split('/').collect::<Vec<_>>();
    let segments = path.split('/').collect::<Vec<_>>();
    pattern.len() == segments.len()
        && pattern.iter().zip(&segments).all(|(expected, actual)| {
            if *expected == "*" {
                !actual.is_empty()
            } else {
                expected == actual
            }
        })
}

/// Stable name for an API rule in bypass audits and governed requests.
pub(super) fn api_tuple(rule: &ApiRule) -> String {
    format!(
        "api:{}:{}",
        rule.method.to_ascii_uppercase(),
        rule.path_glob
    )
}

pub(super) fn is_api_tuple(tuple: &str) -> bool {
    tuple.starts_with("api:")
}

pub(super) fn targets_pull_patch(args: &[OsString]) -> bool {
    let Some((verb, _, index)) = command_head(args) else {
        return false;
    };
    if verb != "api" {
        return false;
    }
    parse_api_request_shape(&args[index..], |value| {
        matches!(value, "--hostname" | "--header" | "-H" | "--cache")
            || is_separate_api_output_filter(value)
    })
    .is_some_and(|shape| {
        shape.method.as_deref() == Some(PULL_EDIT_METHOD)
            && matches_segment_glob(
                PULL_EDIT_PATH_GLOB,
                shape.path.split(['?', '#']).next().unwrap_or(&shape.path),
            )
    })
}

/// A `gh api` call as the shim reads it (arguments from `api` on).
pub(super) struct ApiRequestShape {
    /// The method named by `--method`/`-X`, upper-cased; `None` when unnamed.
    pub(super) method: Option<String>,
    /// The endpoint, with the leading slash upstream `gh` treats as implied.
    pub(super) path: String,
    /// Whether any field or `--input` payload is given.
    pub(super) has_fields: bool,
}

impl ApiRequestShape {
    /// The method upstream `gh` sends: the named one, else POST when a field
    /// or `--input` payload is given, else GET.
    pub(super) fn effective_method(&self) -> String {
        match &self.method {
            Some(method) => method.clone(),
            None if self.has_fields => "POST".to_string(),
            None => "GET".to_string(),
        }
    }
}

pub(super) fn api_request_shape(args: &[OsString]) -> Option<ApiRequestShape> {
    let shape = parse_api_request_shape(args, |_| false);
    if shape.as_ref().is_some_and(|shape| shape.path == "/graphql")
        || !args
            .iter()
            .any(|arg| arg.to_str().is_some_and(is_separate_api_output_filter))
    {
        return shape;
    }
    // A filter can precede `graphql`, so its value is not necessarily the
    // endpoint. Only GraphQL uses this fallback; its readers check the full
    // argument list and decide whether the filter is allowed.
    parse_api_request_shape(args, is_separate_api_output_filter)
        .filter(|shape| shape.path == "/graphql")
        .or(shape)
}

pub(super) fn is_separate_api_output_filter(value: &str) -> bool {
    matches!(value, "--jq" | "-q" | "--template" | "-t")
}

/// Show the flag without its `=value` when that spelling names the flag exactly.
pub(super) fn api_output_filter_flag(value: &str) -> Option<&str> {
    let flag = match value.split_once('=') {
        Some((flag, _)) if is_separate_api_output_filter(flag) => flag,
        _ => value,
    };
    (is_separate_api_output_filter(flag) || flag.starts_with("-q") || flag.starts_with("-t"))
        .then_some(flag)
}

fn parse_api_request_shape(
    args: &[OsString],
    skip_option_value: impl Fn(&str) -> bool,
) -> Option<ApiRequestShape> {
    let mut method = None;
    let mut path = None;
    let mut has_fields = false;
    let mut index = 1;
    while index < args.len() {
        let value = args[index].to_str()?;
        if matches!(value, "--method" | "-X") {
            method = Some(args.get(index + 1)?.to_str()?.to_ascii_uppercase());
            index += 2;
            continue;
        }
        if let Some(method_value) = value
            .strip_prefix("--method=")
            .or_else(|| value.strip_prefix("-X="))
            .or_else(|| value.strip_prefix("-X").filter(|rest| !rest.is_empty()))
        {
            method = Some(method_value.to_ascii_uppercase());
            index += 1;
            continue;
        }
        if is_api_field_argument(value) {
            has_fields = true;
            if matches!(value, "--input" | "--raw-field" | "--field" | "-F" | "-f") {
                args.get(index + 1)?.to_str()?;
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        if skip_option_value(value) {
            args.get(index + 1)?;
            index += 2;
            continue;
        }
        if value.starts_with('-') {
            index += 1;
            continue;
        }
        if path.is_none() {
            path = Some(value.to_string());
        }
        index += 1;
    }
    let path = path?;
    if path == "-" {
        return None;
    }
    // `gh api` accepts the endpoint with or without a leading slash
    // (`repos/o/r/...` and `/repos/o/r/...` are the same request), and the
    // slash-less spelling is the common one. Manifest globs are written with
    // the leading slash, so normalize here; otherwise the everyday form of a
    // declared admin endpoint reads as undeclared and refuses with the wrong
    // reason.
    let path = if path.starts_with('/') || path.starts_with("http") {
        path
    } else {
        format!("/{path}")
    };
    Some(ApiRequestShape {
        method,
        path,
        has_fields,
    })
}

fn is_api_field_argument(value: &str) -> bool {
    ["--input", "--raw-field", "--field"]
        .iter()
        .any(|flag| value == *flag || value.starts_with(&format!("{flag}=")))
        || value == "-F"
        || value.starts_with("-F")
        || value == "-f"
        || value.starts_with("-f")
}
