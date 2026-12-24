//! The API rules a list may give to the bot, and the shape of each request.

use super::*;

/// True for the API rules that may be governed rather than admin: the v14
/// own-comment PATCH; from v22 the review-comment reply POST, the pull request
/// PATCH (title and body) and the three stack writes; and from v33 cancelling a
/// workflow run and starting a workflow. Every other governed API rule stays
/// undeclared, so a signed rule alone cannot widen raw API writes into bot
/// speech.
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
}

/// The fixed canonicalization of a reviewed governed API rule. API rules carry
/// none of their own (manifest canonicalization keys name argv tuples), so the
/// shape is fixed here, next to the reader that produces it.
pub(super) fn governed_api_canonicalization(rule: &ApiRule) -> Canonicalization {
    let strings = |values: &[&str]| values.iter().map(|value| value.to_string()).collect();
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
        actions_runs::CANCEL_GLOB => actions_runs::shape(actions_runs::CANCEL),
        actions_runs::DISPATCH_GLOB => actions_runs::shape(actions_runs::DISPATCH),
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
