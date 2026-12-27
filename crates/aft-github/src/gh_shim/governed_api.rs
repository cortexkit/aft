//! The API rules a list may give to the bot, and the shape of each request.

use super::*;

/// True for the API rules that may be governed rather than admin: the v14
/// own-comment PATCH; from v22 the review-comment reply POST, the pull request
/// PATCH (title and body) and the three stack writes; from v33 cancelling
/// and rerunning a workflow run and starting a workflow; and from v34 deleting
/// a comment. Every other governed API rule stays undeclared, so a rule in the
/// list alone cannot widen raw API writes into bot speech.
pub(super) fn is_reviewed_governed_api_rule(manifest_version: u64, rule: &ApiRule) -> bool {
    let is = |method: &str, glob: &str| {
        rule.method.eq_ignore_ascii_case(method) && rule.path_glob == glob
    };
    (manifest_version >= 14 && is(OWN_COMMENT_PATCH_METHOD, OWN_COMMENT_PATCH_PATH_GLOB))
        || (manifest_version >= 22
            && (is(REVIEW_REPLY_METHOD, REVIEW_REPLY_PATH_GLOB)
                || is(PULL_EDIT_METHOD, PULL_EDIT_PATH_GLOB)
                || is(STACK_WRITE_METHOD, STACK_CREATE_PATH_GLOB)
                || is(STACK_WRITE_METHOD, STACK_ADD_PATH_GLOB)
                || is(STACK_WRITE_METHOD, STACK_UNSTACK_PATH_GLOB)))
        || (manifest_version >= actions_runs::VERSION && actions_runs::is_api(&api_tuple(rule)))
        || (manifest_version >= comment_delete::VERSION && comment_delete::is_api(&api_tuple(rule)))
}

/// The fixed canonicalization of a reviewed governed API rule. API rules carry
/// none of their own (manifest canonicalization keys name argv tuples), so the
/// shape is fixed here, next to the reader that produces it.
pub(super) fn governed_api_canonicalization(rule: &ApiRule) -> Canonicalization {
    let strings = |values: &[&str]| values.iter().map(|value| value.to_string()).collect();
    if comment_delete::is_api(&api_tuple(rule)) {
        return comment_delete::shape();
    }
    match rule.path_glob.as_str() {
        REVIEW_REPLY_PATH_GLOB => Canonicalization {
            argv_forms: strings(&[BODY_ONLY_FORM]),
            target_fields: strings(&["number", "comment_id"]),
            body_fields: strings(&["body"]),
        },
        PULL_EDIT_PATH_GLOB => Canonicalization {
            argv_forms: strings(&["target-and-fields"]),
            target_fields: strings(&["number"]),
            body_fields: strings(PR_EDIT_BODY_FIELDS),
        },
        STACK_CREATE_PATH_GLOB => Canonicalization {
            argv_forms: strings(&[FIELDS_ONLY_FORM]),
            target_fields: Vec::new(),
            body_fields: strings(&["pull_requests"]),
        },
        STACK_ADD_PATH_GLOB => Canonicalization {
            argv_forms: strings(&["target-and-fields"]),
            target_fields: strings(&["stack_number"]),
            body_fields: strings(&["pull_requests"]),
        },
        STACK_UNSTACK_PATH_GLOB => Canonicalization {
            argv_forms: strings(&["target-only"]),
            target_fields: strings(&["stack_number"]),
            body_fields: Vec::new(),
        },
        glob if actions_runs::GLOBS.contains(&glob) => {
            actions_runs::shape(actions_runs::action_of(glob))
        }
        _ => own_comment_patch_canonicalization(),
    }
}

/// The own-comment PATCH is declared by an API rule, which carries no
/// canonicalization of its own (manifest canonicalization keys must name a
/// governed argv tuple). Its shape is fixed here instead: the comment id comes
/// from the endpoint path and the body is the only admitted field.
fn own_comment_patch_canonicalization() -> Canonicalization {
    Canonicalization {
        argv_forms: vec![BODY_ONLY_FORM.to_string()],
        target_fields: vec!["comment_id".to_string()],
        body_fields: vec!["body".to_string()],
    }
}

/// Split `/repos/<owner>/<repo>/issues/comments/<id>` into the canonical
/// repository key and the comment id. Anything else - a full URL, a trailing
/// segment, a non-numeric id - is not the declared endpoint.
pub(super) fn own_comment_patch_target(path: &str) -> Option<(String, String)> {
    let mut segments = path.strip_prefix('/').unwrap_or(path).split('/');
    (segments.next()? == "repos").then_some(())?;
    let owner = segments.next()?;
    let name = segments.next()?;
    (segments.next()? == "issues").then_some(())?;
    (segments.next()? == "comments").then_some(())?;
    let comment_id = segments.next()?;
    if segments.next().is_some() {
        return None;
    }
    if comment_id.is_empty() || !comment_id.chars().all(|value| value.is_ascii_digit()) {
        return None;
    }
    let repository = canonical_repository_key(&format!("{owner}/{name}"))?;
    Some((repository, comment_id.to_string()))
}

/// Read the replacement `body` text of an own-comment PATCH from `-f`/`--raw-field`
/// or a JSON `--input` document, refusing any other field or flag.
pub(super) fn own_comment_patch_payload<R: Read>(
    args: &[OsString],
    body_field: &str,
    stdin: &mut R,
) -> Result<String, CanonicalizeError> {
    let mut fields =
        v22_rows::api_fields_payload(args, &[body_field], "the governed comment PATCH", stdin)?;
    fields
        .remove(body_field)
        .and_then(|value| value.as_str().map(str::to_string))
        .ok_or_else(|| {
            CanonicalizeError::unclassified(format!(
                "the governed comment PATCH requires a {body_field}"
            ))
        })
}
