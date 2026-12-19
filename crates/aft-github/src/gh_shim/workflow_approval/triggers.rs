use super::{children, mapping, rename_guard, Node};

pub(super) fn cannot_be_held(trigger: Option<Node<'_>>, source: &str) -> bool {
    let Some(trigger) = trigger.and_then(|node| rename_guard::yaml_payload(node).ok()) else {
        return false;
    };
    match trigger.kind() {
        "block_mapping" | "flow_mapping" => mapping(trigger, source).is_ok_and(|events| {
            !events.is_empty()
                && events.iter().all(|(event, options)| {
                    independent(event) && options.is_none_or(inspectable_options)
                })
        }),
        "block_sequence" | "flow_sequence" => {
            let events = children(trigger);
            !events.is_empty() && events.iter().all(|node| independent_scalar(*node, source))
        }
        _ => independent_scalar(trigger, source),
    }
}

fn inspectable_options(node: Node<'_>) -> bool {
    rename_guard::yaml_payload(node).is_ok_and(|node| {
        matches!(
            node.kind(),
            "block_mapping" | "flow_mapping" | "block_sequence" | "flow_sequence"
        ) || (node.kind() == "plain_scalar"
            && node
                .named_child(0)
                .is_some_and(|child| child.kind() == "null_scalar"))
    })
}

fn independent_scalar(node: Node<'_>, source: &str) -> bool {
    rename_guard::yaml_scalar(node, source).is_ok_and(|event| independent(&event))
}

fn independent(event: &str) -> bool {
    // Fork PR approval can cover pull_request, pull_request_review,
    // pull_request_review_comment and issue_comment. Unrecognized events are
    // also checked. GitHub says pull_request_target runs regardless of approval.
    // https://docs.github.com/en/actions/writing-workflows/choosing-when-your-workflow-runs/events-that-trigger-workflows#pull-request-events-for-forked-repositories
    // https://docs.github.com/en/repositories/managing-your-repositorys-settings-and-features/enabling-features-for-your-repository/managing-github-actions-settings-for-a-repository#controlling-changes-from-forks-to-workflows-in-public-repositories
    matches!(
        event,
        "branch_protection_rule"
            | "check_run"
            | "check_suite"
            | "create"
            | "delete"
            | "deployment"
            | "deployment_status"
            | "discussion"
            | "discussion_comment"
            | "fork"
            | "gollum"
            | "image_version"
            | "issues"
            | "label"
            | "merge_group"
            | "milestone"
            | "page_build"
            | "public"
            | "pull_request_target"
            | "push"
            | "registry_package"
            | "release"
            | "repository_dispatch"
            | "schedule"
            | "status"
            | "watch"
            | "workflow_call"
            | "workflow_dispatch"
            | "workflow_run"
    )
}
