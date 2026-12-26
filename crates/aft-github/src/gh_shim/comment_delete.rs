//! One issue or pull-request comment deleted by the operator.
//!
//! `gh api -X DELETE repos/OWNER/REPO/issues/comments/ID` and the same path under
//! `pulls` reach GitHub's delete endpoints for a single comment. A harmful
//! comment, such as one telling readers to run malware, sometimes has to come
//! down at once; the bot's own-comment edit does not cover someone else's
//! comment, so deletion runs under the person's login with an audit line and
//! only with `GH_SHIM_BYPASS=operator`.
//!
//! Only that one spelling of each request is admitted. Other DELETE requests
//! aimed at comments, issues or reviews are refused whatever the environment
//! says, rather than allowed by the fallback that lets the person run writes
//! the list doesn't name. Reads and bot-speech edits of comments keep their
//! own routes.

use super::api_rules::{api_args, with_path_segments, Invocation};
use super::repo_scope::valid_repository_component;
use super::*;

/// The version of the command list from which the classifier admits the rows.
const VERSION: u64 = 34;
pub(super) const ISSUE_COMMENT_GLOB: &str = "/repos/*/*/issues/comments/*";
pub(super) const PULL_COMMENT_GLOB: &str = "/repos/*/*/pulls/comments/*";
const HOST: &str = "github.com";

/// One admitted deletion.
struct Request {
    repository: String,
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
    let (owner, name, glob) = match segments.as_slice() {
        ["repos", owner, name, "issues", "comments", id] if is_comment_id(id) => {
            (owner, name, ISSUE_COMMENT_GLOB)
        }
        ["repos", owner, name, "pulls", "comments", id] if is_comment_id(id) => {
            (owner, name, PULL_COMMENT_GLOB)
        }
        _ => return None,
    };
    (valid_repository_component(owner) && valid_repository_component(name)).then(|| Request {
        repository: format!("{owner}/{name}").to_ascii_lowercase(),
        glob,
    })
}

/// A comment's number in an address: digits only, never a placeholder.
fn is_comment_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())
}

/// Whether an endpoint, however it is spelled, sits in a repository's issues,
/// reviews or comments. Only used to refuse odd DELETE calls before another
/// route could run them, so matching a whole neighbourhood here is deliberate;
/// `admitted` alone decides what may run.
fn names_comment_area(endpoint: &str) -> bool {
    with_path_segments(endpoint, |segments| {
        for (index, part) in segments.iter().enumerate() {
            let skip = if part.eq_ignore_ascii_case("repos") {
                3
            } else if part.eq_ignore_ascii_case("repositories") {
                2
            } else {
                continue;
            };
            let rest = segments.get(index + skip..).unwrap_or(&[]);
            let head_is = |words: &[&str]| {
                rest.first().is_some_and(|head| {
                    words.iter().any(|word| head.eq_ignore_ascii_case(word))
                })
            };
            let pull_target = match rest {
                [one] => one.eq_ignore_ascii_case("pulls"),
                [one, id] => one.eq_ignore_ascii_case("pulls") && is_comment_id(id),
                _ => false,
            };
            if head_is(&["issues", "comments"])
                || pull_target
                || (head_is(&["pulls"])
                    && rest.iter().any(|part| {
                        part.eq_ignore_ascii_case("comments") || part.eq_ignore_ascii_case("reviews")
                    }))
            {
                return true;
            }
        }
        false
    })
    // An escape that can't be decoded hides the path.
    .unwrap_or_else(|| {
        let lower = endpoint.to_ascii_lowercase();
        ["comments", "issues", "reviews"].into_iter().any(|word| lower.contains(word))
    })
}

/// How a call is judged for comment deletion. `None` for any other call, which
/// keeps comment reads and the bot's own-comment PATCH on their routes.
fn judge(args: &[OsString]) -> Option<Option<Request>> {
    let api = api_args(args)?;
    match Invocation::parse(api) {
        Some(invocation) => {
            if invocation.effective_method() != "DELETE" || !names_comment_area(invocation.endpoint)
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
            (delete_like && words().any(names_comment_area)).then_some(None)
        }
    }
}

pub(super) fn classify_api(
    args: &[OsString],
    manifest: &Manifest,
    platform: &str,
) -> Option<Classification> {
    let request = judge(args)?;
    Some(
        request
            .filter(|_| manifest.manifest_version >= VERSION)
            .and_then(|request| {
                manifest
                    .api_rules
                    .iter()
                    .find(|rule| {
                        rule.path_glob == request.glob
                            && rule.method.eq_ignore_ascii_case("DELETE")
                            && rule.tier == Tier::Admin
                            && platform_matches(&rule.platform, platform)
                    })
                    .map(|rule| Classification::Admin {
                        tuple: api_tuple(rule),
                    })
            })
            .unwrap_or(Classification::Unclassified),
    )
}

pub(super) fn dispatch(
    args: &[OsString],
    paths: &StatePaths,
    now: u64,
    delegate: impl FnOnce(&[OsString]) -> i32,
) -> Option<i32> {
    let request = judge(args)?;
    // A worker never gets the person's login, whatever it asks for.
    let relay = RelayContext::from_process();
    let worker_refusal = native_guard::permission_from_process().err().or_else(|| {
        native_guard::of_a_worker(&relay).then(|| native_guard::WORKER_MARKED_REFUSAL.to_string())
    });
    if let Some(text) = worker_refusal {
        return Some(refuse(RefusalCode::WorkerNativeGh, &text));
    }
    let Some(request) = request else {
        return Some(refuse_undeclared());
    };
    let Some(manifest) = list_in_force(paths) else {
        return Some(refuse(
            RefusalCode::ManifestUnavailable,
            command_list::texts::NO_LIST_FOR_COMMENT_DELETE,
        ));
    };
    let tuple = request.tuple();
    let listed = |manifest: &Manifest| {
        matches!(
            classify_api(args, manifest, current_platform()),
            Some(Classification::Admin { .. })
        )
    };
    if !listed(&manifest) {
        return Some(refuse_undeclared());
    }
    if !operator_bypass_requested() {
        return Some(refuse_operator_command(
            RefusalCode::AdminTier,
            &format!("`{tuple}` runs under the operator's identity, not the bot's."),
        ));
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
            "{}; the operator can run `gh api` with method DELETE on repos/OWNER/REPO/issues/comments/ID or repos/OWNER/REPO/pulls/comments/ID (ID in digits)",
            command_list::texts::undeclared_operation("this comment deletion")
        ),
    )
}

#[cfg(test)]
#[path = "comment_delete_tests.rs"]
mod tests;
