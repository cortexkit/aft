//! One harmful issue or pull-request comment deleted as the bot, or as the operator.
//!
//! `gh api -X DELETE repos/OWNER/REPO/issues/comments/ID` and the same path under
//! `pulls` reach GitHub's delete endpoints for a single comment. Without
//! `GH_SHIM_BYPASS=operator` the command is governed bot speech on a repository
//! that has a bot: Service Connections checks that the author is a stranger
//! with no ties to the repository and that the bot is within its limit of ten
//! deletions in 24 hours, saves the text, and answers with it. With
//! `GH_SHIM_BYPASS=operator` the command instead runs under the person's login
//! with an audit line, which also serves a repository without a bot.
//!
//! Only these two endpoint paths with a single id segment and DELETE are this
//! module's business. Within them only the strict spelling runs; every other
//! DELETE returns `None` and keeps the route and answer it had before. Comment
//! reads and the bot's own-comment PATCH likewise keep their own routes.

use super::api_rules::{api_args, with_path_segments, Invocation};
use super::repo_scope::valid_repository_component;
use super::*;

/// The version of the command list from which the classifier admits the rows.
pub(super) const VERSION: u64 = 34;
pub(super) const ISSUE_COMMENT_GLOB: &str = "/repos/*/*/issues/comments/*";
pub(super) const PULL_COMMENT_GLOB: &str = "/repos/*/*/pulls/comments/*";
pub(super) const GLOBS: &[&str] = &[ISSUE_COMMENT_GLOB, PULL_COMMENT_GLOB];
const HOST: &str = "github.com";

/// Sentence for a deletion whose outcome nobody can determine. The saved text
/// itself is printed as JSON on standard output beside the exit status.
pub(super) const OUTCOME_UNKNOWN_TEXT: &str =
    "nobody knows whether the comment is gone (the bot's deletion did not finish with a known result); the saved comment text is printed on stdout. Check GitHub before deleting again.";

/// Whether this is the tuple of one of the two comment DELETE rules.
pub(super) fn is_api(tuple: &str) -> bool {
    tuple
        .strip_prefix("api:DELETE:")
        .is_some_and(|glob| GLOBS.contains(&glob))
}

/// The fixed request shape of both rules: only a comment id in `target`.
pub(super) fn shape() -> Canonicalization {
    Canonicalization {
        argv_forms: vec!["target-only".to_string()],
        target_fields: vec!["comment_id".to_string()],
        body_fields: Vec::new(),
    }
}

/// One admitted strict request.
struct Request {
    repository: String,
    comment_id: String,
    glob: &'static str,
}

impl Request {
    fn tuple(&self) -> String {
        format!("api:DELETE:{}", self.glob)
    }
}

fn admitted(invocation: &Invocation) -> Option<Request> {
    // A field or --input without --method makes a POST, and with --method
    // DELETE it still attaches a body that no deletion of a comment needs.
    if invocation.effective_method() != "DELETE"
        || invocation.has_fields
        || invocation.endpoint.contains(['?', '#'])
    {
        return None;
    }
    let path = invocation
        .endpoint
        .strip_prefix('/')
        .unwrap_or(invocation.endpoint);
    let segments: Vec<_> = path.split('/').collect();
    let (owner, name, id, glob) = match segments.as_slice() {
        ["repos", owner, name, "issues", "comments", id] if is_comment_id(id) => {
            (*owner, *name, *id, ISSUE_COMMENT_GLOB)
        }
        ["repos", owner, name, "pulls", "comments", id] if is_comment_id(id) => {
            (*owner, *name, *id, PULL_COMMENT_GLOB)
        }
        _ => return None,
    };
    (valid_repository_component(owner) && valid_repository_component(name)).then(|| Request {
        repository: format!("{owner}/{name}").to_ascii_lowercase(),
        comment_id: id.to_string(),
        glob,
    })
}

/// A comment's number in an address: digits only, never a placeholder.
fn is_comment_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())
}

/// Whether `endpoint` names one of the two comment deletion endpoints
/// (`repos/OWNER/REPO/issues/comments/<one segment>` or the `pulls` path), in
/// any spelling: with a leading slash, dot segments, escapes, or letter case.
/// Anything with another segment count or a different tail (a label, a
/// reaction under a comment, a review) is `false` and keeps its old route.
fn names_comment_endpoint(endpoint: &str) -> bool {
    fn named(segments: &[&str]) -> bool {
        match segments {
            [repos, owner, name, kind, comments, id] => {
                repos.eq_ignore_ascii_case("repos")
                    && !owner.is_empty()
                    && !name.is_empty()
                    && (kind.eq_ignore_ascii_case("issues") || kind.eq_ignore_ascii_case("pulls"))
                    && comments.eq_ignore_ascii_case("comments")
                    && !id.is_empty()
            }
            _ => false,
        }
    }

    let raw_path = endpoint.split(['?', '#']).next().unwrap_or(endpoint);
    let raw_path = raw_path.strip_prefix('/').unwrap_or(raw_path);
    if named(&raw_path.split('/').collect::<Vec<_>>()) {
        return true;
    }
    with_path_segments(endpoint, |segments| named(segments)).unwrap_or(false)
}

/// How a DELETE is judged for comment deletion. `None` for any other call, so
/// every other DELETE, comment read and bot edit keeps today's route. `Some(None)`
/// is a DELETE within the two endpoints that may never run in any identity.
fn judge(args: &[OsString]) -> Option<Option<Request>> {
    let api = api_args(args)?;
    match Invocation::parse(api) {
        Some(invocation) => {
            if invocation.effective_method() != "DELETE"
                || !names_comment_endpoint(invocation.endpoint)
            {
                return None;
            }
            // A flag in front of `api` isn't part of an admitted request.
            Some(admitted(&invocation).filter(|_| api.len() == args.len()))
        }
        // A flag that isn't known can hide which word is the endpoint or hide
        // `-X DELETE` inside a cluster such as `-iXDELETE`.
        None => {
            let words = || api[1..].iter().filter_map(|word| word.to_str());
            let delete_like = words().any(|word| {
                let lower = word.to_ascii_lowercase();
                lower == "delete" || (lower.starts_with('-') && lower.contains("delete"))
            });
            (delete_like && words().any(names_comment_endpoint)).then_some(None)
        }
    }
}

/// Read a comment deletion for the bot: only `target.comment_id`, no body, no
/// local output filters (the governed route never runs upstream `gh`).
pub(super) fn canonicalize_api<R: Read>(
    args: &[OsString],
    tuple: &str,
    canonical: &Canonicalization,
    manifest_version: u64,
    stdin: &mut R,
) -> Result<GovernedRequest, CanonicalizeError> {
    let undeclared =
        || CanonicalizeError::unclassified("comment deletion is not declared in this form");
    let api = api_args(args).ok_or_else(undeclared)?;
    if manifest_version < VERSION || !is_api(tuple) || api.len() != args.len() {
        return Err(undeclared());
    }
    if json!(canonical) != json!(shape()) {
        return Err(undeclared());
    }
    let invocation = Invocation::parse(api).ok_or_else(undeclared)?;
    let request = admitted(&invocation).ok_or_else(undeclared)?;
    if request.tuple() != tuple {
        return Err(undeclared());
    }
    if request
        .comment_id
        .parse::<u64>()
        .ok()
        .filter(|id| *id > 0)
        .is_none()
    {
        return Err(CanonicalizeError::unclassified(
            "the governed comment deletion requires a positive numeric comment id",
        ));
    }
    // Refuses --jq/--template and switches that a governed route cannot run.
    // Fields and --input were already refused by `admitted`, so stdin is never read.
    if !v22_rows::api_payload_items(args, "the governed comment deletion", stdin)?.is_empty() {
        return Err(undeclared());
    }
    Ok(GovernedRequest {
        action: tuple.to_string(),
        target: Map::from_iter([("comment_id".into(), Value::String(request.comment_id))]),
        body: Map::new(),
        repository: Some(request.repository),
        manifest_version,
        edit_last: false,
        author_scope: None,
        invocation: None,
    })
}

/// A completed deletion prints one JSON object with `deleted` and the saved
/// `comment` so the agent can report what it removed.
pub(super) fn confirmation(result: &Value, request: &Value) -> Option<String> {
    if !request
        .get("action")
        .and_then(Value::as_str)
        .is_some_and(is_api)
    {
        return None;
    }
    Some(format!(
        "{}\n",
        json!({
            "deleted": result.get("deleted").cloned().unwrap_or(Value::Bool(true)),
            "comment": result.get("comment").cloned().unwrap_or(Value::Null),
        })
    ))
}

pub(super) fn dispatch(
    args: &[OsString],
    paths: &StatePaths,
    now: u64,
    delegate: impl FnOnce(&[OsString]) -> i32,
) -> Option<i32> {
    let judged = judge(args)?;
    // A worker never gets the person's login, whatever it asks for.
    let relay = RelayContext::from_process();
    let worker_refusal = native_guard::permission_from_process().err().or_else(|| {
        native_guard::of_a_worker(&relay).then(|| native_guard::WORKER_MARKED_REFUSAL.to_string())
    });
    if let Some(text) = worker_refusal {
        return Some(refuse(RefusalCode::WorkerNativeGh, &text));
    }
    let Some(request) = judged else {
        return Some(refuse_undeclared());
    };
    if !operator_bypass_requested() {
        // Without the bypass the strict form belongs to the bot's governed
        // route (or refuses there when the repository has no bot).
        return None;
    }
    let Some(manifest) = list_in_force(paths) else {
        return Some(refuse(
            RefusalCode::ManifestUnavailable,
            command_list::texts::NO_LIST_FOR_COMMENT_DELETE,
        ));
    };
    let tuple = request.tuple();
    let listed = |manifest: &Manifest| {
        manifest.manifest_version >= VERSION
            && manifest.api_rules.iter().any(|rule| {
                rule.path_glob == request.glob
                    && rule.method.eq_ignore_ascii_case("DELETE")
                    && rule.tier == Tier::Governed
                    && platform_matches(&rule.platform, current_platform())
            })
    };
    if !listed(&manifest) {
        return Some(refuse_undeclared());
    }
    // The person's settings can name another GitHub server.
    let mut forwarded = args.to_vec();
    forwarded.extend(["--hostname", HOST].map(OsString::from));
    Some(dispatch_audited_bypass(
        &forwarded,
        &tuple,
        Some(&request.repository),
        &manifest.detectors,
        paths,
        now,
        // The list can go while the audit line is written.
        |forwarded| match list_in_force(paths) {
            Some(manifest) if listed(&manifest) => delegate(forwarded),
            _ => refuse(
                RefusalCode::ManifestUnavailable,
                command_list::texts::NO_LIST_FOR_COMMENT_DELETE,
            ),
        },
    ))
}

fn refuse_undeclared() -> i32 {
    refuse(
        RefusalCode::Unclassified,
        &format!(
            "{}; the declared form is `gh api` with method DELETE on repos/OWNER/REPO/issues/comments/ID or repos/OWNER/REPO/pulls/comments/ID (ID in digits)",
            command_list::texts::undeclared_operation("this comment deletion")
        ),
    )
}

#[cfg(test)]
#[path = "comment_delete_tests.rs"]
mod tests;
