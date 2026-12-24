use super::api_rules::starts_with_ignore_ascii_case;
use super::repo_scope::{address, Address};
use super::{canonical_repository_key, valid_repository_component, CanonicalizeError};

/// A governed CLI call cannot look up a branch on GitHub to discover its PR.
/// Require a positive thread number, optionally named by a URL of the right kind.
/// A workflow run is named the same way, with `actions/runs` as its kind.
pub(super) fn governed_thread_target<'a>(
    target: &'a str,
    segment: &str,
) -> Option<(Option<String>, &'a str)> {
    if let Some(path) = strip_url_prefix(target, "https://github.com/") {
        let (owner, name, kind, digits) = thread_url_parts(path)?;
        if kind != segment
            || !valid_repository_component(owner)
            || !valid_repository_component(name)
        {
            return None;
        }
        let repository = canonical_repository_key(&format!("{owner}/{name}"))?;
        return Some((Some(repository), positive_digits(digits)?));
    }
    let digits = target.strip_prefix('#').unwrap_or_else(|| target.trim());
    Some((None, positive_digits(digits)?))
}

pub(super) fn invalid_thread_target(target: &str, segment: &str) -> CanonicalizeError {
    CanonicalizeError::unclassified(format!(
        "{target}: not a number or https://github.com/<owner>/<repo>/{segment}/<number> URL"
    ))
}

fn positive_digits(digits: &str) -> Option<&str> {
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    (digits.parse::<u64>().ok()? > 0).then_some(digits)
}

/// Trailing path segments, a query, or a fragment do not change the thread
/// that the positional URL names. Only its repository, kind and digits matter.
fn thread_url_parts(path: &str) -> Option<(&str, &str, &str, &str)> {
    let mut segments = path.split('/');
    let owner = segments.next()?;
    let name = segments.next()?;
    let kind = match segments.next()? {
        kind @ ("issues" | "pull") => kind,
        "actions" if segments.next()? == "runs" => "actions/runs",
        _ => return None,
    };
    let digits = segments.next()?.split(['#', '?']).next()?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some((owner, name, kind, digits))
}

/// Repository discovery also runs for upstream commands, so it recognizes
/// HTTP URLs even though governed thread writes accept only HTTPS.
pub(super) fn thread_url_repository(value: &str) -> Option<String> {
    if !starts_with_ignore_ascii_case(value, "https://")
        && !starts_with_ignore_ascii_case(value, "http://")
    {
        return None;
    }
    let Address::GitHub(path) = address(value) else {
        return None;
    };
    let (owner, name, _, _) = thread_url_parts(path)?;
    canonical_repository_key(&format!("{owner}/{name}"))
}

fn strip_url_prefix<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    value
        .get(..prefix.len())?
        .eq_ignore_ascii_case(prefix)
        .then(|| &value[prefix.len()..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_urls_compare_scheme_and_host_case_insensitively() {
        let target = "HTTPS://GitHub.COM/o/r/issues/42";
        assert_eq!(thread_url_repository(target).as_deref(), Some("o/r"));
        assert_eq!(
            governed_thread_target(target, "issues"),
            Some((Some("o/r".into()), "42"))
        );
        assert!(thread_url_repository("HTTPS://GITHUB.COM.example/o/r/issues/42").is_none());
    }
}
