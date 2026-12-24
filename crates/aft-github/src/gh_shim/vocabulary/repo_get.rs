use serde_json::Value;

/// Whether the vocabulary names this kind only to refuse it. It belongs to no
/// action on purpose.
pub(super) fn is_denied(kind: &Value) -> bool {
    kind["class"] == "denied"
}

/// Whether a denied kind has the path of this read. The query doesn't matter.
pub(super) fn is_denied_read(kinds: &[Value], arguments: &Value) -> bool {
    arguments["action"] == "github.repo.get"
        && path_segments(arguments).is_some_and(|segments| denied_path(kinds, &segments))
}

fn denied_path(kinds: &[Value], segments: &[String]) -> bool {
    kinds
        .iter()
        .any(|kind| is_denied(kind) && get_rules(kind, segments).next().is_some())
}

fn path_segments(arguments: &Value) -> Option<Vec<String>> {
    let (owner, repo) = arguments["repository"].as_str()?.split_once('/')?;
    let suffix = arguments["args"]["path"].as_str()?;
    let path = format!("repos/{owner}/{repo}/{suffix}");
    path.split('/').map(decode).collect()
}

/// The ID of the read kind that covers this repository read. The fallback kind
/// is considered only when no other read kind fits both path and query. A path
/// of a denied kind has none.
pub(super) fn selected_kind<'a>(kinds: &'a [Value], arguments: &Value) -> Option<&'a str> {
    let segments = path_segments(arguments)?;
    if denied_path(kinds, &segments) {
        return None;
    }
    let query = &arguments["args"]["query"];
    let fits = |kind: &Value| {
        kind["class"] == "read"
            && get_rules(kind, &segments).any(|rest| {
                rest.get("body").is_none()
                    && query_matches(
                        kind["class"].as_str().unwrap_or_default(),
                        rest.get("query"),
                        query,
                    )
            })
    };
    let mut matched = kinds.iter().filter(|kind| !is_fallback(kind) && fits(kind));
    if let Some(kind) = matched.next() {
        let id = kind["kind"].as_str()?;
        // Two fitting rules mean the vocabulary is ambiguous. The fallback must
        // not hide that by answering in their place.
        return matched.next().is_none().then_some(id);
    }
    // A kind that is denied or needs approval keeps its path to itself.
    // Otherwise adding an unknown query parameter would turn a restricted read
    // into an unrestricted one.
    let restricted = kinds.iter().any(|kind| {
        !is_fallback(kind)
            && kind["approval"] != "none"
            && get_rules(kind, &segments).next().is_some()
    });
    if restricted {
        return None;
    }
    kinds.iter().find(|kind| is_fallback(kind) && fits(kind))?["kind"].as_str()
}

fn is_fallback(kind: &Value) -> bool {
    kind["fallback"] == true
}

/// The kind's GET rules on the REST host whose path fits, whatever its class
/// and whatever the rule says about the query.
fn get_rules<'a>(kind: &'a Value, segments: &'a [String]) -> impl Iterator<Item = &'a Value> {
    kind["requests"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|request| &request["rest"])
        .filter(move |rest| {
            rest["host"] == "api.github.com"
                && rest["method"] == "GET"
                && rest["path"]
                    .as_str()
                    .is_some_and(|template| path_matches(template, segments))
        })
}

fn decode(segment: &str) -> Option<String> {
    let segment = aft_base::percent_decode::percent_decode(segment)?;
    (!segment.is_empty()
        && !matches!(segment.as_str(), "." | "..")
        && !segment
            .bytes()
            .any(|byte| matches!(byte, b'/' | b'\\') || byte.is_ascii_control()))
    .then_some(segment)
}

fn path_matches(template: &str, segments: &[String]) -> bool {
    let Some(template) = template.strip_prefix('/') else {
        return false;
    };
    let mut parts = template.split('/').peekable();
    let mut segments = segments.iter();
    while let Some(part) = parts.next() {
        if part
            .strip_prefix('{')
            .and_then(|part| part.strip_suffix("*}"))
            .is_some()
        {
            let tail = segments.as_slice();
            return parts.peek().is_none()
                && !tail.is_empty()
                && tail.iter().all(|segment| segment.len() <= 255)
                && tail.iter().map(String::len).sum::<usize>() + tail.len() - 1 <= 1024;
        }
        if !segments
            .next()
            .is_some_and(|segment| segment_matches(part, segment))
        {
            return false;
        }
    }
    segments.next().is_none()
}

fn segment_matches(part: &str, segment: &str) -> bool {
    match part {
        "{owner}" => {
            let (owner, suffix) = segment.split_once('_').unwrap_or((segment, ""));
            owner.len() <= 39
                && owner
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && owner
                    .as_bytes()
                    .last()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && owner
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                && (!segment.contains('_')
                    || !suffix.is_empty()
                        && suffix.len() <= 16
                        && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric()))
        }
        "{repo}" => {
            segment.len() <= 100
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        }
        "{number}" => positive_decimal(segment, 2_147_483_647),
        "{id}" => positive_decimal(segment, 9_007_199_254_740_991),
        "{sha}" => {
            matches!(segment.len(), 40 | 64)
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        }
        "{name}" => segment.len() <= 255,
        literal => literal == segment,
    }
}

fn positive_decimal(segment: &str, max: u64) -> bool {
    !segment.starts_with('0')
        && segment.bytes().all(|byte| byte.is_ascii_digit())
        && segment
            .parse::<u64>()
            .is_ok_and(|value| (1..=max).contains(&value))
}

fn query_matches(class: &str, rule: Option<&Value>, query: &Value) -> bool {
    let Some(rule) = rule else {
        return class == "read"
            || query.is_null()
            || query.as_object().is_some_and(|fields| fields.is_empty());
    };
    let Some(fields) = rule.as_object() else {
        return false;
    };
    if fields
        .keys()
        .any(|key| !matches!(key.as_str(), "required" | "optional" | "forbidden"))
    {
        return false;
    }
    let keys = |field: &str| rule[field].as_array().into_iter().flatten();
    keys("required").all(|key| key.as_str().is_some_and(|key| query.get(key).is_some()))
        && query
            .as_object()
            .into_iter()
            .flat_map(|query| query.keys())
            .all(|key| {
                !keys("forbidden").any(|field| field == key.as_str())
                    && keys("required")
                        .chain(keys("optional"))
                        .any(|field| field == key.as_str())
            })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn query_constraint_absent_on_read_allows_any_query() {
        assert!(query_matches(
            "read",
            None,
            &json!({"page":"2", "anything":"else"})
        ));
        assert!(query_matches("read", None, &Value::Null));
    }

    #[test]
    fn query_constraint_absent_on_nonread_allows_no_query() {
        assert!(query_matches("write", None, &Value::Null));
        assert!(!query_matches("write", None, &json!({"page":"2"})));
    }

    #[test]
    fn query_constraint_empty_allows_no_query_for_any_class() {
        for class in ["read", "write"] {
            let rule = json!({});
            assert!(query_matches(class, Some(&rule), &json!({})));
            assert!(!query_matches(class, Some(&rule), &json!({"page":"2"})));
        }
    }
}
