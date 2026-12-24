//! Which writes the operator bypass may not run while the list of bots is
//! unread.

use std::ffi::OsString;

use super::super::{
    actions_runs, api_request_shape, api_rules, command_head, is_review_thread_tuple,
    is_reviewed_operator_label_tuple, parse_operator_label_edit, Classification, LabelTarget,
    Manifest, WriteTarget,
};
use super::OwnerSource;

/// First path segments of GitHub API endpoints that act on an account and never
/// on a repository. Any other endpoint may reach a repository without naming it
/// in a way the shim reads, such as a GraphQL node id or `/repositories/<id>`.
const ACCOUNT_ENDPOINTS: &[&str] = &[
    "user",
    "users",
    "gists",
    "orgs",
    "notifications",
    "enterprises",
];

/// Whether this write must wait until Service Connections says who owns its
/// target.
///
/// An unread list says "unknown", not "nobody". The bypass runs a command under
/// the operator's login, which is right for bot speech only where no bot
/// speaks. So it may run only what it also runs on a repository with a bot, and
/// writes that act on no repository.
pub(in crate::gh_shim) fn owner_required(
    args: &[OsString],
    manifest: &Manifest,
    classification: &Classification,
    target: &WriteTarget,
) -> bool {
    manifest.owner_source == OwnerSource::Unreadable
        && match classification {
            Classification::Mechanical
            | Classification::Admin { .. }
            | Classification::Destructive => false,
            Classification::Governed { tuple, .. } => {
                !runs_as_operator_anywhere(args, manifest, tuple)
            }
            Classification::Unclassified => may_reach_a_repository(args, target),
        }
}

/// Declared commands that the bypass runs under the operator's login, with an
/// audit line, on every repository: queueing a merge, a command on workflow
/// runs, an admitted review-thread mutation, and an edit that changes only
/// labels.
fn runs_as_operator_anywhere(args: &[OsString], manifest: &Manifest, tuple: &str) -> bool {
    if actions_runs::operator_twin(tuple).is_some() || is_review_thread_tuple(tuple) {
        return true;
    }
    let label_target = match tuple {
        "pr edit" => LabelTarget::PullRequest,
        _ => LabelTarget::Issue,
    };
    is_reviewed_operator_label_tuple(manifest.manifest_version, tuple)
        && parse_operator_label_edit(args, label_target).is_ok()
}

fn may_reach_a_repository(args: &[OsString], target: &WriteTarget) -> bool {
    if !matches!(target, WriteTarget::NotARepository { .. }) {
        return true;
    }
    let endpoint = command_head(args)
        .filter(|(verb, _, _)| verb == "api")
        .and_then(|(_, _, index)| api_request_shape(&args[index..]));
    endpoint.is_some_and(|shape| {
        !api_rules::with_path_segments(&shape.path, |segments| {
            segments
                .first()
                .is_some_and(|first| ACCOUNT_ENDPOINTS.contains(first))
        })
        .unwrap_or(false)
    })
}
